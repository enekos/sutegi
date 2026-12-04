//! Numbers survive parse → serialize exactly, and the parser enforces the RFC
//! 8259 grammar instead of whatever `f64::from_str` happens to accept.

use sutegi_json::Json;

#[test]
fn integers_beyond_f64_precision_round_trip_exactly() {
    for text in [
        "9007199254740993",     // 2^53 + 1: the first integer f64 rounds
        "-9007199254740993",    //
        "9223372036854775807",  // i64::MAX
        "-9223372036854775808", // i64::MIN
        "18446744073709551615", // u64::MAX: past i64, kept as its digits
        "123456789012345678901234567890",
    ] {
        let v = Json::parse(text).unwrap();
        assert_eq!(v.to_string(), text, "round trip of {text}");
        assert_eq!(Json::parse(&v.to_string()).unwrap(), v);
    }
    let id = Json::parse("[9007199254740993]").unwrap();
    assert_eq!(id[0].as_i64(), Some(9_007_199_254_740_993));
    assert_eq!(Json::int(i64::MAX).as_i64(), Some(i64::MAX));
    assert_eq!(Json::int(i64::MAX).to_string(), "9223372036854775807");
    assert_eq!(
        Json::int(9_007_199_254_740_993).to_string(),
        "9007199254740993"
    );
}

#[test]
fn as_i64_refuses_values_it_cannot_hold() {
    // Past i64: no saturation to i64::MAX.
    assert_eq!(Json::parse("9223372036854775808").unwrap().as_i64(), None);
    assert_eq!(Json::parse("1e300").unwrap().as_i64(), None);
    assert_eq!(Json::parse("2.5").unwrap().as_i64(), None);
    // Integral spellings that fit are still integers.
    assert_eq!(Json::parse("1.0").unwrap().as_i64(), Some(1));
    assert_eq!(Json::parse("1e3").unwrap().as_i64(), Some(1000));
    assert_eq!(Json::parse("-0").unwrap().as_i64(), Some(0));
}

#[test]
fn long_decimals_keep_their_digits() {
    // More significant digits than f64 holds: kept verbatim, not rounded.
    let money = "12345678901234567.89";
    assert_eq!(Json::parse(money).unwrap().to_string(), money);
    // Ordinary floats are unchanged.
    assert_eq!(Json::parse("0.1").unwrap().to_string(), "0.1");
    assert_eq!(
        Json::parse("0.30000000000000004").unwrap().to_string(),
        "0.30000000000000004"
    );
    assert_eq!(Json::parse("1.5e3").unwrap().to_string(), "1500");
    assert_eq!(Json::parse("1e300").unwrap().to_string(), "1e300");
}

#[test]
fn rejects_non_json_number_grammar() {
    for bad in [
        "01",
        "-01",
        "1.",
        "-.5",
        ".5",
        "+1",
        "1e",
        "1e+",
        "--1",
        "0x10",
        "NaN",
        "-NaN",
        "inf",
        "-inf",
        "Infinity",
        "-Infinity",
        "1.e5",
        "[01]",
        "[1.]",
        "{\"a\":-}",
    ] {
        assert!(Json::parse(bad).is_err(), "{bad:?} must be rejected");
    }
    for good in [
        "0",
        "-0",
        "0.5",
        "-0.5",
        "1e5",
        "1E+5",
        "1e-5",
        "10",
        "-10.25e-2",
    ] {
        assert!(Json::parse(good).is_ok(), "{good:?} must parse");
    }
    // Out of f64 range is still an error, not a silent `null`.
    assert!(Json::parse("1e400").is_err());
}

#[test]
fn rejects_raw_control_characters_in_strings() {
    for bad in [
        "\"a\nb\"",
        "\"\t\"",
        "\"\u{0}\"",
        "\"\u{1f}\"",
        "{\"k\r\":1}",
    ] {
        assert!(Json::parse(bad).is_err(), "{bad:?} must be rejected");
    }
    // Escaped, they are fine; DEL (0x7f) and non-ASCII are not control chars
    // in JSON's sense.
    assert_eq!(Json::parse(r#""a\nb""#).unwrap().as_str(), Some("a\nb"));
    assert_eq!(
        Json::parse("\"\u{7f}é\"").unwrap().as_str(),
        Some("\u{7f}é")
    );
}

#[test]
fn duplicate_keys_keep_the_last_value() {
    let v = Json::parse(r#"{"a":1,"a":2}"#).unwrap();
    assert_eq!(v["a"].as_i64(), Some(2));
    assert_eq!(v.as_object().map(|m| m.len()), Some(1));
}
