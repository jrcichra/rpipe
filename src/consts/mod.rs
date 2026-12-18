pub const JOB_ID_HEADER: &str = "Job-Id";
pub const EXPECTED_SIZE_HEADER: &str = "Expected-Size";
pub const EXPECTED_POSITION_HEADER: &str = "Expected-Position";
/// Largest chunk (request body) accepted by the server. The client enforces
/// the same limit so it fails at startup instead of hanging on 413 retries.
pub const MAX_CHUNK_SIZE: usize = 32 * 1024 * 1024;
