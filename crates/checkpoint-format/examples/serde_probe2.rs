fn main() {
    for text in [
        r#""\u12""#,
        r#""\ud800\ud800""#,
        r#""\ud83dA""#,
        "\"\u{FFFD}\"",
        r#""\ud800 ""#,
        "{\"a\":1}",
        "5e-324",
        "[1.5]",
        "{\"k\":1e400}",
    ] {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(v) => println!("{text:?} -> {v:?}"),
            Err(e) => println!("{text:?} -> ERR [{e}]"),
        }
    }
    // invalid UTF-8 outside strings
    for (label, bytes) in [
        ("raw-ff", &b"\xff"[..]),
        ("ff-in-ws", &b"[1,\xff]"[..]),
        (
            "bad-utf8-in-key",
            &[b'{', b'"', 0xc3, 0x28, b'"', b':', b'1', b'}'][..],
        ),
    ] {
        match serde_json::from_slice::<serde_json::Value>(bytes) {
            Ok(v) => println!("{label} -> {v:?}"),
            Err(e) => println!("{label} -> ERR [{e}]"),
        }
    }
    let err = serde_json::from_str::<serde_json::Value>("[1,").unwrap_err();
    println!(
        "classify: line={} col={} eof={} syntax={} data={}",
        err.line(),
        err.column(),
        err.is_eof(),
        err.is_syntax(),
        err.is_data()
    );
}
