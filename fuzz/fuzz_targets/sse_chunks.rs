#![no_main]

use awaken_mcp_wire::SseParser;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. Raw byte-level metamorphic oracle: 1-byte splits across arbitrary byte
    //    sequences (including mid-UTF-8 multibyte boundaries) must yield the
    //    exact same events and limit-exceeded decision as one whole slice.
    let mut whole_bytes = SseParser::new();
    let mut expected_bytes = whole_bytes.push_bytes(data);
    expected_bytes.extend(whole_bytes.finish());

    let mut byte_by_byte = SseParser::new();
    let mut observed_bytes = Vec::new();
    for b in data.chunks(1) {
        observed_bytes.extend(byte_by_byte.push_bytes(b));
    }
    observed_bytes.extend(byte_by_byte.finish());
    assert_eq!(observed_bytes, expected_bytes);
    assert_eq!(byte_by_byte.exceeded_limit(), whole_bytes.exceeded_limit());

    // 2. UTF-8 string split oracle across every valid char boundary.
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    let mut whole = SseParser::new();
    let mut expected = whole.push(input);
    expected.extend(whole.finish());

    for split in (0..=input.len()).filter(|split| input.is_char_boundary(*split)) {
        let mut chunked = SseParser::new();
        let mut observed = chunked.push(&input[..split]);
        observed.extend(chunked.push(&input[split..]));
        observed.extend(chunked.finish());
        assert_eq!(observed, expected);
    }
});
