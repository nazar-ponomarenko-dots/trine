use bytes::BytesMut;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

impl SseEvent {
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
}

#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: BytesMut,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    pub fn next_event(&mut self) -> Option<SseEvent> {
        loop {
            let (event_end, next_start) = find_event_boundary(&self.buf)?;
            let raw = self.buf.split_to(next_start);
            let text = String::from_utf8_lossy(&raw[..event_end]);
            if let Some(event) = parse_event(&text) {
                return Some(event);
            }
        }
    }

    pub fn buffered(&self) -> &[u8] {
        &self.buf
    }
}

fn find_event_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < buf.len() {
        match buf[i] {
            b'\n' => {
                if i + 1 < buf.len() && buf[i + 1] == b'\n' {
                    return Some((i, i + 2));
                }
                if i + 2 < buf.len() && buf[i + 1] == b'\r' && buf[i + 2] == b'\n' {
                    return Some((i, i + 3));
                }
            }
            b'\r' => {
                if i + 1 < buf.len() && buf[i + 1] == b'\r' {
                    return Some((i, i + 2));
                }
                if i + 2 < buf.len() && buf[i + 1] == b'\n' && buf[i + 2] == b'\n' {
                    return Some((i, i + 3));
                }
                if i + 3 < buf.len()
                    && buf[i + 1] == b'\n'
                    && buf[i + 2] == b'\r'
                    && buf[i + 3] == b'\n'
                {
                    return Some((i, i + 4));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_event(text: &str) -> Option<SseEvent> {
    let mut data_lines: Vec<&str> = Vec::new();
    let mut event_name: Option<String> = None;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => data_lines.push(value),
            "event" => event_name = Some(value.to_string()),
            _ => {}
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    Some(SseEvent {
        event: event_name,
        data: data_lines.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_all(decoder: &mut SseDecoder) -> Vec<SseEvent> {
        let mut out = Vec::new();
        while let Some(ev) = decoder.next_event() {
            out.push(ev);
        }
        out
    }

    #[test]
    fn decodes_utf8_split_on_every_third_byte() {
        let body = "data: {\"text\":\"Привет 🚀\"}\r\n\r\ndata: [DONE]\r\n\r\n";
        let bytes = body.as_bytes();
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for chunk in bytes.chunks(3) {
            decoder.feed(chunk);
            events.extend(collect_all(&mut decoder));
        }
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"text\":\"Привет 🚀\"}");
        assert!(events[1].is_done());
        assert!(decoder.buffered().is_empty());
    }

    #[test]
    fn supports_lf_crlf_and_multiline_data() {
        let body = "event: delta\r\ndata: {\"a\":\n\
                    data: 1}\n\n\
                    : keepalive\n\n\
                    data: [DONE]\n\n";
        let mut decoder = SseDecoder::new();
        decoder.feed(body.as_bytes());
        let events = collect_all(&mut decoder);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].event.as_deref(), Some("delta"));
        assert_eq!(events[0].data, "{\"a\":\n1}");
        assert!(events[1].is_done());
    }

    #[test]
    fn keeps_incomplete_event_buffered() {
        let mut decoder = SseDecoder::new();
        decoder.feed(b"data: {\"partial\":");
        assert!(decoder.next_event().is_none());
        decoder.feed(b"true}\n\n");
        let ev = decoder.next_event().expect("event completes");
        assert_eq!(ev.data, "{\"partial\":true}");
    }

    #[test]
    fn cr_only_separator_is_supported() {
        let mut decoder = SseDecoder::new();
        decoder.feed(b"data: one\r\rdata: two\r\r");
        let events = collect_all(&mut decoder);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "one");
        assert_eq!(events[1].data, "two");
    }
}
