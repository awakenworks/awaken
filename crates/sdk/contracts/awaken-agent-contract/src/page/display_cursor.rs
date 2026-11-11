// @formal surface exclude=read_port_contract
// @formal owner docs/design/runtime-persistence.md
// @formal reason: Exact decimal representation of existing positive read coordinates only;
// @formal reason: no new identity, effect authority, cursor ordering or storage mutation.
//! The one positive display-cursor serde kernel, before JSON reaches a browser.
use serde::{Deserialize, Deserializer, Serializer};

pub fn serialize<S: Serializer>(cursor: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&cursor.to_string())
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = String::deserialize(deserializer)?;
    let cursor = value.parse::<u64>().map_err(serde::de::Error::custom)?;
    if cursor == 0 || cursor.to_string() != value {
        return Err(serde::de::Error::custom(
            "display cursor must be exact nonzero decimal text",
        ));
    }
    Ok(cursor)
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Coordinate(#[serde(with = "super")] u64);
    #[test]
    fn exact_positive_display_preserves_large_u64_and_rejects_missing_numeric_or_legacy_zero() {
        // C1 positive canonical decimal -> exact original u64, including >2^53
        // and MAX; C2 0/noncanonical/overflow/number/null -> decode refusal.
        // Existing historical numeric/zero source cursors do NOT use this codec.
        for value in [1, 9_007_199_254_740_993, u64::MAX] {
            let wire = format!("\"{value}\"");
            assert_eq!(serde_json::to_string(&Coordinate(value)).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<Coordinate>(&wire).unwrap(),
                Coordinate(value)
            );
        }
        for value in [
            "\"0\"",
            "\"01\"",
            "\"+1\"",
            "\"18446744073709551616\"",
            "1",
            "null",
            "\"x\"",
        ] {
            assert!(
                serde_json::from_str::<Coordinate>(value).is_err(),
                "C2 {value}"
            );
        }
    }
}
