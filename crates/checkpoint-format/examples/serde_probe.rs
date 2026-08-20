//! Probe: what serde_json actually does with the compatibility-critical
//! inputs, before the candidate-B conversion layer is written. Run:
//!   cargo run -p checkpoint-format --example serde_probe

fn main() {
    // 1. Number semantics: does an integer literal parse EXACTLY (i64/u64)
    //    or with f64 rounding like JSON.parse?
    for text in [
        "9007199254740993",
        "9007199254740992",
        "9007199254740991",
        "1e21",
        "-0",
        "5e-324",
        "1e2",
        "5.0",
        "1e400",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(v) => println!("{text:>22} -> {v:?}"),
            Err(e) => println!("{text:>22} -> ERR {e}"),
        }
    }

    // 2. Duplicate keys into Value: last-wins? first-wins?
    let v: serde_json::Value = serde_json::from_str(r#"{"a":1,"a":2,"b":3}"#).unwrap();
    println!("dup-keys -> {v:?}");

    // 3. __proto__ as a key.
    let v: serde_json::Value = serde_json::from_str(r#"{"__proto__":1,"a":2}"#).unwrap();
    println!("proto -> {v:?}");

    // 4. Lone surrogates and escapes.
    for text in [
        r#""\ud800""#,
        r#""\udfff""#,
        r#""\ud800A""#,
        r#""\ud83d\ude00""#,
        r#""\x""#,
    ] {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(v) => println!("{text:>16} -> {v:?}"),
            Err(e) => println!("{text:>16} -> ERR {e}"),
        }
    }

    // 5. Invalid UTF-8 through from_slice.
    for (label, bytes) in [
        ("invalid-utf8", &b"\"\xff\""[..]),
        ("bom", &b"\xef\xbb\xbf{}"[..]),
        ("nul-byte", &b"[\x00]"[..]),
    ] {
        match serde_json::from_slice::<serde_json::Value>(bytes) {
            Ok(v) => println!("{label:>14} -> {v:?}"),
            Err(e) => println!("{label:>14} -> ERR {e}"),
        }
    }

    // 6. Depth behavior with the DEFAULT recursion limit.
    for depth in [100, 127, 128, 129, 512, 513] {
        let text = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(_) => println!("depth {depth:>5} -> ok"),
            Err(e) => println!("depth {depth:>5} -> ERR {e}"),
        }
    }

    // 7. Trailing content / empty input.
    for text in [
        "",
        " ",
        "1 2",
        "01",
        "+1",
        ".5",
        "NaN",
        "Infinity",
        "[1,]",
        "{\"a\":1,}",
    ] {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(v) => println!("{text:?} -> {v:?}"),
            Err(e) => println!("{text:?} -> ERR {e}"),
        }
    }
}
