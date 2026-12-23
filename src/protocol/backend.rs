use serde::Deserialize;

use crate::backend::clip;

/// Parsed text-frame messages received from a backend worker.
///
/// Binary frames (audio data) are forwarded directly without going through
/// this enum.
#[derive(Debug)]
pub enum BackendMessage {
    Queued,
    Done {
        /// None if the backend gave none that makes sense.
        audio_duration: Option<f64>,
    },
    Error {
        message: String,
    },
    /// Anything else: the start of the text, see `clip`.
    Unknown(String),
}

#[derive(Debug, Deserialize)]
struct RawBackendText {
    #[serde(rename = "type")]
    msg_type: String,
}

#[derive(Debug, Deserialize)]
struct RawDone {
    audio_duration: f64,
}

#[derive(Debug, Deserialize)]
struct RawError {
    message: Option<String>,
}

impl BackendMessage {
    /// Parse a text frame from the backend into a structured message.
    pub fn from_text(text: &str) -> Self {
        // From an array serde would take the fields in their order.
        if !text.trim_start().starts_with('{') {
            return Self::Unknown(clip(text).to_owned());
        }
        let raw: RawBackendText = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(_) => return Self::Unknown(clip(text).to_owned()),
        };

        match raw.msg_type.as_str() {
            "queued" => Self::Queued,
            // Whatever its other fields are: all the audio has been sent.
            "done" => Self::Done {
                audio_duration: serde_json::from_str(text)
                    .ok()
                    .map(|done: RawDone| done.audio_duration)
                    .filter(|seconds| *seconds >= 0.0),
            },
            "error" => match serde_json::from_str(text) {
                Ok(RawError { message }) => Self::Error {
                    message: message.unwrap_or_else(|| "unknown backend error".into()),
                },
                Err(_) => Self::Unknown(clip(text).to_owned()),
            },
            _ => Self::Unknown(clip(text).to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::connection::MAX_DETAIL_BYTES;

    #[test]
    fn parse_queued() {
        let msg = BackendMessage::from_text(r#"{"type":"queued","queue_depth":0}"#);
        assert!(matches!(msg, BackendMessage::Queued));
    }

    #[test]
    fn parse_done() {
        let msg = BackendMessage::from_text(
            r#"{"type":"done","audio_duration":3.2,"total_time":2.5,"rtf":1.28,"total_bytes":153600}"#,
        );
        match msg {
            BackendMessage::Done { audio_duration } => {
                assert_eq!(audio_duration, Some(3.2));
            }
            _ => panic!("expected Done"),
        }
    }

    #[test]
    fn parse_error() {
        let msg = BackendMessage::from_text(r#"{"type":"error","message":"Worker busy"}"#);
        assert!(matches!(msg, BackendMessage::Error { message } if message == "Worker busy"));
    }

    #[test]
    fn parse_invalid_json() {
        let msg = BackendMessage::from_text("{invalid json [[[");
        assert!(matches!(msg, BackendMessage::Unknown(_)));
    }

    #[test]
    fn parse_unknown_type() {
        let msg = BackendMessage::from_text(r#"{"type":"unexpected_galaxy","data":42}"#);
        assert!(matches!(msg, BackendMessage::Unknown(_)));
    }

    /// The arrays hold the fields in their order, which serde would accept.
    #[test]
    fn only_an_object_is_a_message() {
        for text in [
            r#"["queued"]"#,
            r#" ["done"]"#,
            r#"["error"]"#,
            r#""queued""#,
            "null",
            "",
        ] {
            let msg = BackendMessage::from_text(text);
            assert!(matches!(msg, BackendMessage::Unknown(kept) if kept == text));
        }
        // As the mock backend writes them, and with blanks ahead.
        for blanks in ["", " \r\n\t"] {
            let parse = |text: &str| BackendMessage::from_text(&format!("{blanks}{text}"));
            let queued = parse(r#"{"type": "queued", "queue_depth": 0}"#);
            assert!(matches!(queued, BackendMessage::Queued));
            let done = parse(
                r#"{"type": "done", "audio_duration": 1.6, "total_time": 0.9, "rtf": 1.78, "total_bytes": 76800}"#,
            );
            assert!(matches!(
                done,
                BackendMessage::Done {
                    audio_duration: Some(1.6)
                }
            ));
            let busy = "Worker busy \u{2014} one request at a time";
            let error = parse(
                r#"{"type": "error", "message": "Worker busy \u2014 one request at a time"}"#,
            );
            assert!(matches!(error, BackendMessage::Error { message } if message == busy));
        }
    }

    #[test]
    fn unknown_text_is_kept_only_up_to_the_limit() {
        // An odd offset, so that the limit falls inside a character.
        let huge = format!("x{}", "é".repeat(1 << 20));
        let unexpected = format!(r#"{{"type":"{huge}"}}"#);
        let bad_error = format!(r#"{{"type":"error","message":["{huge}"]}}"#);
        for text in [&huge, &unexpected, &bad_error, "{invalid json [[[]"] {
            let BackendMessage::Unknown(kept) = BackendMessage::from_text(text) else {
                panic!("understood");
            };
            assert!(text.starts_with(&kept));
            let longest = text.len().min(MAX_DETAIL_BYTES);
            assert!(kept.len() <= longest && kept.len() + 1 >= longest);
        }
    }
}
