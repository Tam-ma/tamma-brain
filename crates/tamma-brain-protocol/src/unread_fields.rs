//! Names of the receipt fields of a request that this protocol version does
//! not have. The typed parse skips such a field; this names it for the log.

use std::{collections::BTreeSet, fmt, sync::OnceLock};

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};

/// At most this many names of one body.
pub const MAX_NAMES: usize = 16;
const MAX_NAME_LEN: usize = 40;

/// The names of the unread top-level fields of `body`'s `receipt`, sorted.
/// `(other)` stands for one that is not a plain field name, since a name comes
/// from the client. Values are skipped, never built or kept.
pub fn unread_receipt_fields(body: &[u8]) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut de = serde_json::Deserializer::from_slice(body);
    // Not an object, or not JSON: the typed parse answers for that.
    let _ = Fields(&mut names, false).deserialize(&mut de);
    names.into_iter().collect()
}

/// The receipt's own fields, from its schema.
fn known(name: &str) -> bool {
    static KNOWN: OnceLock<BTreeSet<String>> = OnceLock::new();
    KNOWN
        .get_or_init(|| {
            let schema = serde_json::json!(schemars::schema_for!(crate::StepReceipt));
            let fields = schema["properties"].as_object();
            fields
                .into_iter()
                .flatten()
                .map(|(k, _)| k.clone())
                .collect()
        })
        .contains(name)
}

/// The fields of the request, or (`true`) of its receipt.
struct Fields<'a>(&'a mut BTreeSet<String>, bool);

impl<'de> DeserializeSeed<'de> for Fields<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Fields<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let Fields(names, in_receipt) = self;
        while let Some(name) = map.next_key::<String>()? {
            if !in_receipt && name == "receipt" {
                map.next_value_seed(Fields(names, true))?;
                continue;
            }
            map.next_value::<IgnoredAny>()?;
            if in_receipt && names.len() < MAX_NAMES && !known(&name) {
                let plain = (1..=MAX_NAME_LEN).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
                names.insert(if plain { name } else { "(other)".into() });
            }
        }
        Ok(())
    }
}
