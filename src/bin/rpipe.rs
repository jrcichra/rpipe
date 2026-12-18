use anyhow::{anyhow, Context};
use clap::Parser;
use log::{info, warn};
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue},
    StatusCode,
};
use rpipe::consts::{
    EXPECTED_POSITION_HEADER, EXPECTED_SIZE_HEADER, JOB_ID_HEADER, MAX_CHUNK_SIZE,
};
use rpipe::{recovery_for_mismatch, Recovery};
use serde_json::{json, Value};
use std::io::{BufReader, Read};
use std::time::Duration;

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct Args {
    #[clap(long, env)]
    url: String,
    #[clap(long, env)]
    headers: Option<String>,
    #[clap(long, env)]
    command: String,
    #[clap(long, env, default_value_t= 1 * 1024 * 1024)]
    chunk_size: usize,
    #[clap(long, env, default_value_t = 4000)]
    backoff: u64,
    #[clap(long, env, default_value = "")]
    resume: String,
    #[clap(long, env, default_value_t = 60)]
    timeout: u64,
}

#[tokio::main]
async fn main() -> Result<(), anyhow::Error> {
    simple_logger::init_with_level(log::Level::Info)?;
    let args = Args::parse();

    if args.chunk_size == 0 || args.chunk_size > MAX_CHUNK_SIZE {
        return Err(anyhow!(
            "chunk size must be between 1 and {} bytes (the server rejects larger bodies), got {}",
            MAX_CHUNK_SIZE,
            args.chunk_size
        ));
    }

    let create_url = format!("{}/create", args.url);
    let upload_url = format!("{}/upload", args.url);
    let done_url = format!("{}/done", args.url);

    // build headers from arg
    let mut additional_headers = HeaderMap::new();
    if let Some(headers) = args.headers {
        for header in headers.split(",") {
            let (key, value) = header
                .split_once("=")
                .context("could not find = separator in header")?;
            // from_bytes is needed here, otherwise static lifetime strings are required
            // https://users.rust-lang.org/t/add-dynamic-custom-headers-with-reqwest/87149/2
            additional_headers.insert(
                HeaderName::from_bytes(key.as_bytes())?,
                HeaderValue::from_bytes(value.as_bytes())?,
            );
        }
    }

    // attach to stdin
    let stdin = std::io::stdin();

    // build a client
    let client = reqwest::Client::builder()
        .default_headers(additional_headers)
        .user_agent("rpipe")
        .timeout(Duration::new(args.timeout, 0))
        .build()?;

    let mut job_id = args.resume;
    if job_id.is_empty() {
        // create a new job with a command
        let resp = client.post(&create_url).body(args.command).send().await?;

        // make sure the request was successful
        if resp.status() != StatusCode::OK {
            return Err(anyhow!(
                "bad return code when creating job. expected 200 OK, got {}. body: {}",
                resp.status(),
                resp.text().await?
            ));
        }

        // the text of the response is the job id
        job_id = resp.text().await?;
        if job_id.is_empty() {
            return Err(anyhow!("bad job id when creating"));
        }
        info!("job id: {} (save it to --resume if this dies)", job_id);
    } else {
        info!("resuming job {}", job_id);
    }

    let mut reader = BufReader::new(stdin);

    // read chunks of stdin bytes
    let mut position = 0;
    loop {
        let mut buf = vec![0; args.chunk_size];
        let mut bytes_read = 0;
        loop {
            let bytes = reader.read(&mut buf[bytes_read..])?;
            bytes_read += bytes;
            if bytes <= 0 {
                // End of input
                break;
            }
        }

        if bytes_read <= 0 {
            info!("complete");
            break;
        }

        // keeping track of how many bytes we've read
        position += bytes_read;

        // Since we didn't use up the full buffer we need to shorten it
        // to just the data.
        if bytes_read < args.chunk_size {
            buf.truncate(bytes_read);
        }

        // loop for every time a chunk errors out
        loop {
            info!("uploading chunk of length: {}...", bytes_read);
            // clone the buffer because body() moves the data
            let body = buf.clone();
            let response_result = client
                .post(&upload_url)
                .body(body)
                .header(EXPECTED_SIZE_HEADER, bytes_read)
                .header(EXPECTED_POSITION_HEADER, position)
                .header(JOB_ID_HEADER, &job_id)
                .send()
                .await;

            let resp = match response_result {
                Ok(data) => data,
                Err(e) => {
                    info!("uploaded chunk errored: {:?}", e);
                    tokio::time::sleep(Duration::from_millis(args.backoff)).await;
                    continue;
                }
            };

            // Permanent failures: retrying this chunk can never succeed.
            if resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::GONE {
                return Err(anyhow!(
                    "server rejected the job ({}). The job is gone, likely because the server restarted. body: {}",
                    resp.status(),
                    resp.text().await?
                ));
            }

            // make sure the request was successful
            if resp.status() != StatusCode::OK {
                let status = resp.status();
                let json = match resp.json::<Value>().await {
                    Ok(b) => b,
                    Err(e) => json!({"error":format!("could not get text from body: {e}")}),
                };
                info!(
                    "bad return code when uploading chunk. expected 200 OK, got {}. json: {}",
                    status, json,
                );

                // The server reports its position in the error. Decide how to
                // catch up: skip a chunk we already sent, or fast-forward when
                // resuming a job the server is ahead of.
                match recovery_for_mismatch(&json, bytes_read, position) {
                    Some(Recovery::SkipChunk) => {
                        info!("server already has this chunk, skipping");
                        break;
                    }
                    Some(Recovery::Resume {
                        overlap,
                        from_stdin,
                    }) => {
                        if from_stdin > 0 {
                            // The server's position is past our buffer: drop the
                            // buffer and fast-forward stdin to the server.
                            info!("resuming: skipping {} bytes of stdin", from_stdin);
                            let mut remaining = from_stdin;
                            while remaining > 0 {
                                let mut scratch = vec![0; remaining.min(1024 * 1024)];
                                let n = reader.read(&mut scratch)?;
                                if n == 0 {
                                    return Err(anyhow!(
                                        "stdin ended before reaching the server's position; cannot resume this input"
                                    ));
                                }
                                remaining -= n;
                            }
                            position += from_stdin;
                            break;
                        }
                        // The server is inside our buffer: send only the tail
                        // it does not have yet.
                        info!("resuming: sending the last {} bytes of the buffer", overlap);
                        let start = bytes_read - overlap;
                        buf = buf[start..].to_vec();
                        bytes_read = overlap;
                        continue;
                    }
                    None => {
                        warn!("could not recover from this error, retrying");
                    }
                }

                tokio::time::sleep(Duration::from_millis(args.backoff)).await;
                continue;
            }

            // the request was successful, break
            info!("uploaded chunk successfully");
            break;
        }
    }

    // tell the server we're done
    let resp = client
        .post(&done_url)
        .header(JOB_ID_HEADER, &job_id)
        .send()
        .await?;

    // make sure the request was successful
    if resp.status() != StatusCode::OK {
        return Err(anyhow!(
            "bad return code when completing job. expected 200 OK, got {} body: {}",
            resp.status(),
            resp.text().await?
        ));
    }

    // the remote command's exit code decides whether the pipe succeeded
    let body: Value = resp.json().await?;
    match body.get("exit_code").and_then(Value::as_i64) {
        Some(0) => info!("remote command exited cleanly"),
        Some(code) => return Err(anyhow!("remote command exited with code {}", code)),
        None => return Err(anyhow!("remote command was killed by a signal")),
    }

    // all done
    info!("stream upload complete");
    Ok(())
}
