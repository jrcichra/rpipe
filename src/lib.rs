pub mod consts;

use serde_json::Value;

/// What the client should do after the server rejects a chunk with a
/// position mismatch.
#[derive(Debug, PartialEq)]
pub enum Recovery {
    /// The server already has this exact chunk (the ack was lost). Move on
    /// to the next chunk instead of re-sending.
    SkipChunk,
    /// The job was resumed and the server is ahead of this session. Send the
    /// last `overlap` bytes of the current buffer (the server does not have
    /// them yet), or, when the server's position is past the buffer, read and
    /// discard `from_stdin` more bytes from stdin. Exactly one of the two is
    /// non-zero.
    Resume { overlap: usize, from_stdin: usize },
}

/// Parse the server's position-mismatch error and decide how to catch up.
///
/// The server reports `expected` = its position + the rejected chunk's size
/// and `received` = the position header we sent. Returns `None` when the
/// error is not a position mismatch this client can recover from.
pub fn recovery_for_mismatch(json: &Value, bytes_read: usize, position: usize) -> Option<Recovery> {
    let expected = json.get("expected")?.as_str()?.parse::<usize>().ok()?;
    let received = json.get("received")?.as_str()?.parse::<usize>().ok()?;

    // The header we sent must be the position we believe we are at.
    if received != position {
        return None;
    }

    // The server's position error reports expected = server_position + bytes_read.
    let server_position = expected.checked_sub(bytes_read)?;

    match server_position.cmp(&position) {
        std::cmp::Ordering::Equal => Some(Recovery::SkipChunk),
        std::cmp::Ordering::Less => Some(Recovery::Resume {
            overlap: position - server_position,
            from_stdin: 0,
        }),
        std::cmp::Ordering::Greater => Some(Recovery::Resume {
            overlap: 0,
            from_stdin: server_position - position,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn skips_chunk_the_server_already_has() {
        // The ack for a full 1MB chunk was lost: the server is one chunk ahead.
        let json = json!({"expected": "2097152", "received": "1048576"});
        assert_eq!(
            recovery_for_mismatch(&json, 1048576, 1048576),
            Some(Recovery::SkipChunk)
        );
    }

    #[test]
    fn skips_partial_last_chunk_too() {
        // Regression: the old check used chunk_size, so a lost ack for the
        // final (partial) chunk hung forever. 1MB + 451424-byte last chunk,
        // server has everything, ack lost.
        let json = json!({"expected": "1951424", "received": "1500000"});
        assert_eq!(
            recovery_for_mismatch(&json, 451424, 1500000),
            Some(Recovery::SkipChunk)
        );
    }

    #[test]
    fn resume_sends_buffer_tail_when_server_is_inside_buffer() {
        // Resumed session, first chunk: we read bytes 0..1048576, the server
        // already has 0..500000 from the previous session.
        let json = json!({"expected": "1548576", "received": "1048576"});
        assert_eq!(
            recovery_for_mismatch(&json, 1048576, 1048576),
            Some(Recovery::Resume {
                overlap: 548576,
                from_stdin: 0
            })
        );
    }

    #[test]
    fn resume_skips_stdin_when_server_is_past_buffer() {
        // Resumed session: the server has 5000000 bytes, this session has
        // only read 1048576 so far.
        let json = json!({"expected": "6048576", "received": "1048576"});
        assert_eq!(
            recovery_for_mismatch(&json, 1048576, 1048576),
            Some(Recovery::Resume {
                overlap: 0,
                from_stdin: 3951424
            })
        );
    }

    #[test]
    fn ignores_errors_it_cannot_parse() {
        // A 413 or proxy error body has no position details.
        let json = json!({"error": "payload too large"});
        assert_eq!(recovery_for_mismatch(&json, 1048576, 1048576), None);

        // A size-mismatch error (sizes, not positions) must not be mistaken
        // for a position error.
        let json = json!({"expected": "1048576", "received": "100"});
        assert_eq!(recovery_for_mismatch(&json, 1048576, 5000000), None);

        // Non-numeric details.
        let json = json!({"expected": "abc", "received": "1"});
        assert_eq!(recovery_for_mismatch(&json, 1, 1), None);
    }
}
