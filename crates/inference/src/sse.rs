//! Incremental, bounded Server-Sent Events parser (CHAT-03).
//!
//! Pure and synchronous: bytes go in, complete events come out. The parser
//! never performs I/O and never holds more than one line plus one event in
//! memory, both bounded by [`SseLimits`].

/// Memory bounds of the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SseLimits {
    /// Maximum length of one line, in bytes, line terminator excluded.
    pub max_line_bytes: usize,
    /// Maximum size of one event (data, event name and id), in bytes.
    pub max_event_bytes: usize,
}

impl Default for SseLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: 256 * 1024,
            max_event_bytes: 1024 * 1024,
        }
    }
}

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    /// Value of the `event:` field, when present.
    pub event: Option<String>,
    /// All `data:` values of the event joined with `\n`.
    pub data: String,
    /// Value of the `id:` field, when present.
    pub id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseError {
    /// A line or an event is larger than the configured bound.
    LimitExceeded { what: &'static str, limit: usize },
    /// A complete line is not valid UTF-8.
    InvalidUtf8,
}

impl std::fmt::Display for SseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LimitExceeded { what, limit } => {
                write!(f, "SSE {what} is larger than the limit of {limit} bytes")
            }
            Self::InvalidUtf8 => write!(f, "SSE stream contains invalid UTF-8"),
        }
    }
}

impl std::error::Error for SseError {}

const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Incremental parser. Feed it bytes split at any offset.
#[derive(Debug)]
pub struct SseParser {
    limits: SseLimits,
    /// Bytes of the current, still unterminated line.
    line: Vec<u8>,
    /// The previous byte was a CR: a following LF belongs to the same
    /// line ending, even when it arrives in the next chunk.
    after_cr: bool,
    /// No line has been completed yet (a leading BOM is dropped).
    first_line: bool,
    data: String,
    has_data: bool,
    event: Option<String>,
    id: Option<String>,
    /// First error met; returned by every later call.
    failed: Option<SseError>,
}

impl SseParser {
    pub fn new(limits: SseLimits) -> Self {
        Self {
            limits,
            line: Vec::new(),
            after_cr: false,
            first_line: true,
            data: String::new(),
            has_data: false,
            event: None,
            id: None,
            failed: None,
        }
    }

    /// Consume a chunk of bytes and return the events it completes.
    ///
    /// Events completed before a failure are never lost: when a chunk
    /// holds valid events followed by an invalid line, the events are
    /// returned first and the error is returned by the next call. An error
    /// is permanent: every later call returns it again.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let mut out = Vec::new();
        match self.feed_inner(bytes, &mut out) {
            Ok(()) => Ok(out),
            Err(error) => {
                self.failed = Some(error);
                if out.is_empty() { Err(error) } else { Ok(out) }
            }
        }
    }

    fn feed_inner(&mut self, bytes: &[u8], out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        let mut rest = bytes;
        while !rest.is_empty() {
            if self.after_cr {
                self.after_cr = false;
                if rest[0] == b'\n' {
                    rest = &rest[1..];
                    continue;
                }
            }
            match rest.iter().position(|b| *b == b'\n' || *b == b'\r') {
                Some(pos) => {
                    self.push_line_bytes(&rest[..pos])?;
                    self.after_cr = rest[pos] == b'\r';
                    rest = &rest[pos + 1..];
                    self.end_line(out)?;
                }
                None => {
                    self.push_line_bytes(rest)?;
                    rest = &[];
                }
            }
        }
        Ok(())
    }

    /// Signal the end of the stream. A last unterminated line is processed,
    /// and a pending event is dispatched only if it has data.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let mut out = Vec::new();
        self.after_cr = false;
        if !self.line.is_empty()
            && let Err(error) = self.end_line(&mut out)
        {
            self.failed = Some(error);
            return Err(error);
        }
        self.dispatch(&mut out);
        Ok(out)
    }

    fn push_line_bytes(&mut self, bytes: &[u8]) -> Result<(), SseError> {
        // The BOM allowance keeps the limit exact for the visible line.
        let allowance = if self.first_line { BOM.len() } else { 0 };
        if self.line.len() + bytes.len() > self.limits.max_line_bytes + allowance {
            return Err(SseError::LimitExceeded {
                what: "line",
                limit: self.limits.max_line_bytes,
            });
        }
        self.line.extend_from_slice(bytes);
        Ok(())
    }

    fn end_line(&mut self, out: &mut Vec<SseEvent>) -> Result<(), SseError> {
        let raw = std::mem::take(&mut self.line);
        let mut bytes: &[u8] = &raw;
        if self.first_line {
            self.first_line = false;
            if let Some(stripped) = bytes.strip_prefix(&BOM) {
                bytes = stripped;
            }
        }
        if bytes.len() > self.limits.max_line_bytes {
            return Err(SseError::LimitExceeded {
                what: "line",
                limit: self.limits.max_line_bytes,
            });
        }
        let line = std::str::from_utf8(bytes).map_err(|_| SseError::InvalidUtf8)?;
        if line.is_empty() {
            self.dispatch(out);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => {
                let separator = usize::from(self.has_data);
                self.check_event_size(self.data.len() + separator + value.len(), true, true)?;
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            "event" => {
                self.check_event_size(self.data.len() + value.len(), false, true)?;
                self.event = Some(value.to_string());
            }
            // An id containing NUL is ignored, as the SSE standard requires.
            "id" if !value.contains('\0') => {
                self.check_event_size(self.data.len() + value.len(), true, false)?;
                self.id = Some(value.to_string());
            }
            // `retry` and unknown fields are ignored.
            _ => {}
        }
        Ok(())
    }

    /// `base` already counts the data and the new value; add the other
    /// fields that stay unchanged.
    fn check_event_size(
        &self,
        base: usize,
        count_event: bool,
        count_id: bool,
    ) -> Result<(), SseError> {
        let mut total = base;
        if count_event {
            total += self.event.as_ref().map_or(0, String::len);
        }
        if count_id {
            total += self.id.as_ref().map_or(0, String::len);
        }
        if total > self.limits.max_event_bytes {
            return Err(SseError::LimitExceeded {
                what: "event",
                limit: self.limits.max_event_bytes,
            });
        }
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        let data = std::mem::take(&mut self.data);
        let event = self.event.take();
        let id = self.id.take();
        if std::mem::take(&mut self.has_data) {
            out.push(SseEvent { event, data, id });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_chunks(chunks: &[&[u8]]) -> Result<Vec<SseEvent>, SseError> {
        let mut parser = SseParser::new(SseLimits::default());
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.feed(chunk)?);
        }
        events.extend(parser.finish()?);
        Ok(events)
    }

    fn parse(bytes: &[u8]) -> Vec<SseEvent> {
        parse_chunks(&[bytes]).unwrap()
    }

    fn data(text: &str) -> SseEvent {
        SseEvent {
            event: None,
            data: text.to_string(),
            id: None,
        }
    }

    const SAMPLE: &str = concat!(
        ": keep-alive comment\r\n",
        "event: message\r\n",
        "id: 42\r\n",
        "data: {\"t\":\"h\u{e9}llo\"}\r\n",
        "\r\n",
        "data: \u{65e5}\u{672c}\n",
        "data:second line \u{1f600}\n",
        "\n",
        "retry: 1000\r",
        "data: bare cr\r",
        "\r",
        "data: [DONE]\n",
        "\n",
    );

    fn sample_events() -> Vec<SseEvent> {
        vec![
            SseEvent {
                event: Some("message".into()),
                data: "{\"t\":\"h\u{e9}llo\"}".into(),
                id: Some("42".into()),
            },
            data("\u{65e5}\u{672c}\nsecond line \u{1f600}"),
            data("bare cr"),
            data("[DONE]"),
        ]
    }

    #[test]
    fn chat_03_sse_whole_sample_parses() {
        assert_eq!(parse(SAMPLE.as_bytes()), sample_events());
    }

    #[test]
    fn chat_03_sse_split_at_every_offset_gives_identical_events() {
        let bytes = SAMPLE.as_bytes();
        for split in 0..=bytes.len() {
            let events = parse_chunks(&[&bytes[..split], &bytes[split..]]).unwrap();
            assert_eq!(events, sample_events(), "split at byte {split}");
        }
    }

    #[test]
    fn chat_03_sse_split_at_every_pair_of_offsets_gives_identical_events() {
        let bytes = SAMPLE.as_bytes();
        for a in 0..=bytes.len() {
            for b in a..=bytes.len() {
                let events = parse_chunks(&[&bytes[..a], &bytes[a..b], &bytes[b..]]).unwrap();
                assert_eq!(events, sample_events(), "split at bytes {a} and {b}");
            }
        }
    }

    #[test]
    fn chat_03_sse_one_byte_at_a_time_gives_identical_events() {
        let chunks: Vec<&[u8]> = SAMPLE.as_bytes().chunks(1).collect();
        assert_eq!(parse_chunks(&chunks).unwrap(), sample_events());
    }

    #[test]
    fn chat_03_sse_multibyte_characters_split_across_chunks() {
        for text in [
            "\u{e9}",
            "\u{65e5}\u{672c}",
            "\u{1f600}",
            "a\u{e9}\u{1f600}z",
        ] {
            let stream = format!("data: {text}\n\n");
            let bytes = stream.as_bytes();
            for split in 0..=bytes.len() {
                let events = parse_chunks(&[&bytes[..split], &bytes[split..]]).unwrap();
                assert_eq!(events, vec![data(text)], "{text:?} split at {split}");
            }
        }
    }

    #[test]
    fn chat_03_sse_crlf_line_endings() {
        assert_eq!(
            parse(b"data: a\r\n\r\ndata: b\r\n\r\n"),
            vec![data("a"), data("b")]
        );
    }

    #[test]
    fn chat_03_sse_crlf_split_between_cr_and_lf() {
        let events = parse_chunks(&[b"data: a\r", b"\n\r", b"\ndata: b\r", b"\n\r\n"]).unwrap();
        assert_eq!(events, vec![data("a"), data("b")]);
    }

    #[test]
    fn chat_03_sse_bare_cr_line_endings() {
        assert_eq!(parse(b"data: a\r\rdata: b\r\r"), vec![data("a"), data("b")]);
    }

    #[test]
    fn chat_03_sse_mixed_line_endings() {
        assert_eq!(
            parse(b"data: a\r\n\ndata: b\r\r\ndata: c\n\r"),
            vec![data("a"), data("b"), data("c")]
        );
    }

    #[test]
    fn chat_03_sse_multiline_data_joined_with_newline() {
        assert_eq!(
            parse(b"data: one\ndata: two\ndata:\ndata: four\n\n"),
            vec![data("one\ntwo\n\nfour")]
        );
    }

    #[test]
    fn chat_03_sse_comments_are_ignored() {
        assert_eq!(
            parse(b": ping\n\n:\n: data: not data\ndata: x\n: mid\n\n"),
            vec![data("x")]
        );
    }

    #[test]
    fn chat_03_sse_done_marker_is_plain_data() {
        assert_eq!(
            parse(b"data: {}\n\ndata: [DONE]\n\n"),
            vec![data("{}"), data("[DONE]")]
        );
    }

    #[test]
    fn chat_03_sse_only_one_space_after_colon_is_removed() {
        assert_eq!(
            parse(b"data:a\n\ndata: b\n\ndata:  c\n\n"),
            vec![data("a"), data("b"), data(" c")]
        );
    }

    #[test]
    fn chat_03_sse_event_id_retry_and_unknown_fields() {
        let events = parse(b"event: delta\nid: 7\nretry: 5\nfoo: bar\ndata\ndata: x:y\n\n");
        assert_eq!(
            events,
            vec![SseEvent {
                event: Some("delta".into()),
                data: "\nx:y".into(),
                id: Some("7".into()),
            }]
        );
    }

    #[test]
    fn chat_03_sse_event_without_data_is_not_dispatched() {
        assert_eq!(parse(b"event: ping\nid: 1\n\ndata: x\n\n"), vec![data("x")]);
    }

    #[test]
    fn chat_03_sse_finish_dispatches_final_event_only_with_data() {
        assert_eq!(parse(b"data: tail"), vec![data("tail")]);
        assert_eq!(parse(b"data: tail\n"), vec![data("tail")]);
        assert_eq!(parse(b"data: tail\r"), vec![data("tail")]);
        assert_eq!(parse(b"event: only"), vec![]);
        assert_eq!(parse(b": comment"), vec![]);
        assert_eq!(parse(b""), vec![]);
    }

    #[test]
    fn chat_03_sse_feed_does_not_dispatch_before_blank_line() {
        let mut parser = SseParser::new(SseLimits::default());
        assert_eq!(parser.feed(b"data: a\n").unwrap(), vec![]);
        assert_eq!(parser.feed(b"\n").unwrap(), vec![data("a")]);
        assert_eq!(parser.finish().unwrap(), vec![]);
    }

    #[test]
    fn chat_03_sse_leading_bom_is_dropped() {
        assert_eq!(parse(b"\xEF\xBB\xBFdata: a\n\n"), vec![data("a")]);
        let events = parse_chunks(&[b"\xEF", b"\xBB", b"\xBFdata: a\n\n"]).unwrap();
        assert_eq!(events, vec![data("a")]);
    }

    #[test]
    fn chat_03_sse_line_limit_exceeded() {
        let limits = SseLimits {
            max_line_bytes: 16,
            max_event_bytes: 1024,
        };
        let mut parser = SseParser::new(limits);
        assert_eq!(parser.feed(b"data: 0123456789\n").unwrap(), vec![]);
        let err = parser.feed(b"data: 0123456789A").unwrap_err();
        assert_eq!(
            err,
            SseError::LimitExceeded {
                what: "line",
                limit: 16
            }
        );
    }

    #[test]
    fn chat_03_sse_line_limit_bounds_an_unterminated_line_fed_in_pieces() {
        let limits = SseLimits {
            max_line_bytes: 64,
            max_event_bytes: 1024,
        };
        let mut parser = SseParser::new(limits);
        let mut result = Ok(Vec::new());
        for _ in 0..100 {
            result = parser.feed(b"xxxxxxxx");
            if result.is_err() {
                break;
            }
        }
        assert!(matches!(
            result,
            Err(SseError::LimitExceeded { what: "line", .. })
        ));
    }

    #[test]
    fn chat_03_sse_event_limit_exceeded() {
        let limits = SseLimits {
            max_line_bytes: 64,
            max_event_bytes: 20,
        };
        let mut parser = SseParser::new(limits);
        assert_eq!(parser.feed(b"data: 0123456789\n").unwrap(), vec![]);
        let err = parser.feed(b"data: 0123456789\n").unwrap_err();
        assert_eq!(
            err,
            SseError::LimitExceeded {
                what: "event",
                limit: 20
            }
        );
    }

    #[test]
    fn chat_03_sse_event_limit_is_per_event() {
        let limits = SseLimits {
            max_line_bytes: 64,
            max_event_bytes: 12,
        };
        let mut parser = SseParser::new(limits);
        for _ in 0..50 {
            assert_eq!(
                parser.feed(b"data: 0123456789\n\n").unwrap(),
                vec![data("0123456789")]
            );
        }
    }

    #[test]
    fn chat_03_sse_events_before_an_error_are_returned_then_error_is_sticky() {
        let mut parser = SseParser::new(SseLimits::default());
        let events = parser.feed(b"data: good\n\ndata: \xff\n\ndata: later\n\n");
        assert_eq!(events.unwrap(), vec![data("good")]);
        assert_eq!(
            parser.feed(b"data: x\n\n").unwrap_err(),
            SseError::InvalidUtf8
        );
        assert_eq!(parser.finish().unwrap_err(), SseError::InvalidUtf8);
    }

    #[test]
    fn chat_03_sse_invalid_utf8_is_an_error() {
        let mut parser = SseParser::new(SseLimits::default());
        assert_eq!(
            parser.feed(b"data: \xff\xfe\n").unwrap_err(),
            SseError::InvalidUtf8
        );
    }

    #[test]
    fn chat_03_sse_truncated_utf8_at_end_of_stream_is_an_error() {
        let mut parser = SseParser::new(SseLimits::default());
        assert_eq!(parser.feed(b"data: \xe6\x97").unwrap(), vec![]);
        assert_eq!(parser.finish().unwrap_err(), SseError::InvalidUtf8);
    }
}
