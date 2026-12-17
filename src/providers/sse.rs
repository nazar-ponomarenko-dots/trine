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

    struct FuzzRng(u64);

    impl FuzzRng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            if n == 0 {
                0
            } else {
                (self.next() as usize) % n
            }
        }
    }

    #[test]
    fn fuzz_random_bytes_never_panic_and_match_whole_feed() {
        let mut rng = FuzzRng(0x9E37_79B9_7F4A_7C15);
        for case in 0..300 {
            let len = rng.below(160);
            let mut bytes = Vec::with_capacity(len);
            for _ in 0..len {
                bytes.push((rng.next() & 0xff) as u8);
            }
            let mut whole = SseDecoder::new();
            whole.feed(&bytes);
            let expected = collect_all(&mut whole);
            let mut incremental = SseDecoder::new();
            let mut actual = Vec::new();
            let mut offset = 0usize;
            while offset < bytes.len() {
                let step = 1 + rng.below(8);
                let end = (offset + step).min(bytes.len());
                incremental.feed(&bytes[offset..end]);
                actual.extend(collect_all(&mut incremental));
                offset = end;
            }
            actual.extend(collect_all(&mut incremental));
            assert_eq!(actual, expected, "chunk divergence in case {case}");
            assert_eq!(
                incremental.buffered(),
                whole.buffered(),
                "buffered divergence in case {case}"
            );
        }
    }

    #[test]
    fn fuzz_structured_sse_frames_match_single_byte_streaming() {
        let pieces = [
            "data: hello",
            "data:{\"a\":1}",
            "event: delta",
            ": keepalive",
            "",
            "data: [DONE]",
            "\r",
            "\n",
            "\n\n",
            "\r\n\r\n",
            "data: Привет 🚀",
            "\u{0}",
        ];
        let mut rng = FuzzRng(0xD1B5_4A32_D192_ED03);
        for _ in 0..200 {
            let mut body = String::new();
            let count = rng.below(25);
            for _ in 0..count {
                body.push_str(pieces[rng.below(pieces.len())]);
                if rng.below(2) == 0 {
                    body.push('\n');
                }
            }
            let bytes = body.as_bytes();
            let mut whole = SseDecoder::new();
            whole.feed(bytes);
            let expected = collect_all(&mut whole);
            let mut bytewise = SseDecoder::new();
            let mut actual = Vec::new();
            for byte in bytes {
                bytewise.feed(std::slice::from_ref(byte));
                actual.extend(collect_all(&mut bytewise));
            }
            actual.extend(collect_all(&mut bytewise));
            assert_eq!(actual, expected);
        }
    }
}
