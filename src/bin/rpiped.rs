use anyhow::{anyhow, Context};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use clap::Parser;
use log::info;
use rpipe::consts::{
    EXPECTED_POSITION_HEADER, EXPECTED_SIZE_HEADER, JOB_ID_HEADER, MAX_CHUNK_SIZE,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::RwLock;
use uuid::Uuid;

struct Job {
    child: Child,
    position: usize,
}

#[derive(Default)]
struct Server {
    jobs: HashMap<String, Job>,
}

struct ServerError {
    error: anyhow::Error,
    details: Option<HashMap<String, String>>,
    status: u16,
}

impl ServerError {
    fn not_found(error: anyhow::Error) -> Self {
        Self {
            error,
            details: None,
            status: StatusCode::NOT_FOUND.as_u16(),
        }
    }

    // The job's command is no longer running. Retrying can never succeed.
    fn gone(error: anyhow::Error) -> Self {
        Self {
            error,
            details: None,
            status: StatusCode::GONE.as_u16(),
        }
    }
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        // add details if there are any
        let mut json_data = HashMap::new();
        if let Some(details) = self.details {
            json_data = details;
        }
        json_data.insert("error".to_string(), self.error.to_string());

        let response = Json(json_data).into_response();
        Response::builder()
            .status(self.status)
            .body(response.into_body())
            .unwrap()
    }
}
// This enables using `?` on functions that return `Result<_, anyhow::Error>` to turn them into
// `Result<_, ServerError>`. That way you don't need to do that manually.
impl<E> From<E> for ServerError
where
    E: Into<anyhow::Error>,
{
    fn from(err: E) -> Self {
        Self {
            error: err.into(),
            details: None,
            status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
        }
    }
}

type SharedServer = Arc<RwLock<Server>>;

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct Args {
    #[clap(long, env, default_value_t = 3000)]
    port: u16,
}

#[tokio::main]
async fn main() {
    simple_logger::init_with_level(log::Level::Info).unwrap();
    let args = Args::parse();
    let server = SharedServer::default();

    let app = Router::new()
        .route("/create", post(create))
        .route("/upload", post(upload))
        .route("/done", post(done))
        // Chunks can be larger than axum's default 2MB body limit. The client
        // enforces the same ceiling, so anything past this is a bug.
        .layer(DefaultBodyLimit::max(MAX_CHUNK_SIZE))
        .with_state(Arc::clone(&server));

    let bind = format!("0.0.0.0:{}", args.port);
    info!("listening on {}", &bind);
    let listener = TcpListener::bind(&bind).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

async fn create(State(state): State<SharedServer>, command: String) -> Result<String, ServerError> {
    // the command is the text body of create

    // spawn the command into a child process
    let child = Command::new("sh")
        .arg("-c")
        .arg(command.clone())
        .stdin(Stdio::piped())
        .spawn()?;

    // create a new job id
    let job_id = Uuid::new_v4().to_string();

    // build a new job with the job id
    let job = Job { child, position: 0 };

    // add the job to our state
    state.write().await.jobs.insert(job_id.clone(), job);

    // return the job id
    info!("created job id {} with command {}", job_id, command);
    Ok(job_id)
}

async fn upload(
    State(state): State<SharedServer>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<String, ServerError> {
    let job_id = headers
        .get(JOB_ID_HEADER)
        .context("could not process job id header")?
        .to_str()?;

    let expected_size = headers
        .get(EXPECTED_SIZE_HEADER)
        .context("could not process size header")?
        .to_str()?
        .parse::<usize>()?;

    let client_expected_position = headers
        .get(EXPECTED_POSITION_HEADER)
        .context("could not process position header")?
        .to_str()?
        .parse::<usize>()?;

    // make sure the length of bytes in the body is what we expected to get
    let received_size = bytes.len();
    if received_size != expected_size {
        let mut details = HashMap::new();
        details.insert("expected".to_string(), expected_size.to_string());
        details.insert("received".to_string(), received_size.to_string());
        return Err(ServerError {
            details: Some(details),
            error: anyhow!(
                "unexpected size. expected {}, received {}",
                expected_size,
                received_size
            ),
            status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
        });
    }

    let mut locks = state.write().await;

    let our_expected_position;
    let write_result = {
        let Some(job) = locks.jobs.get_mut(job_id) else {
            return Err(ServerError::not_found(anyhow!(
                "could not find job id in memory"
            )));
        };

        // make sure the position matches what we want
        our_expected_position = job.position + expected_size;
        if client_expected_position != our_expected_position {
            let mut details = HashMap::new();
            details.insert("expected".to_string(), our_expected_position.to_string());
            details.insert("received".to_string(), client_expected_position.to_string());
            return Err(ServerError {
                details: Some(details),
                error: anyhow!(
                    "unexpected position. expected {}, received {}",
                    our_expected_position,
                    client_expected_position
                ),
                status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
            });
        }

        // send the bytes into the process
        job.child
            .stdin
            .as_mut()
            .context("could not get stdin for job")?
            .write_all(&bytes)
            .await
    };

    match write_result {
        Ok(()) => {
            // update the job with the new position
            locks
                .jobs
                .get_mut(job_id)
                .context("job vanished during write")?
                .position = our_expected_position;

            // return the job id
            info!("successfully processed chunk for job id {}", job_id);
            Ok("ok".to_string())
        }
        Err(e) => {
            // The command is no longer reading (it exited or its pipe broke).
            // Drop the job so we don't leak the process, and tell the client
            // not to retry.
            locks.jobs.remove(job_id);
            Err(ServerError::gone(anyhow!(
                "job's command is no longer running: {}",
                e
            )))
        }
    }
}

async fn done(
    State(state): State<SharedServer>,
    headers: HeaderMap,
) -> Result<Json<Value>, ServerError> {
    // get the job based on the job id header
    let job_id = headers
        .get(JOB_ID_HEADER)
        .context("could not find job id header")?
        .to_str()?;

    // find the job from this job_id and remove it. The lock is released before
    // waiting: a slow command must not block the other jobs.
    let mut job = {
        let mut locks = state.write().await;
        let Some(job) = locks.jobs.remove(job_id) else {
            return Err(ServerError::not_found(anyhow!(
                "could not find job id in memory"
            )));
        };
        job
    };

    let stdin = job.child.stdin.take().context("could not take stdin")?;
    drop(stdin); // close stdin

    // wait for the job to end
    let status = job.child.wait().await.context("could not wait on child")?;
    info!("successfully completed job id {}", job_id);
    Ok(Json(json!({ "exit_code": status.code() })))
}
