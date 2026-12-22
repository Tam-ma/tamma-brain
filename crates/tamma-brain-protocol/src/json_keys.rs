//! Refuse a JSON body that names an object key twice.
//!
//! Typed fields already refuse a repeat, but a map or a `serde_json::Value`
//! keeps the last of two keys silently (`"status":"failed","status":"succeeded"`),
//! so a cell, which refuses repeats itself, would never see the first one.
//! [`refuse_duplicate_keys`] walks the body once, without building a `Value`.

use std::{cell::Cell, collections::HashSet, fmt};

use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};

/// The bad-request message for a body that names an object key twice.
pub const ERROR_DUPLICATE_KEY: &str = "duplicate_key";
/// The bad-request message for a body nested deeper than [`MAX_JSON_DEPTH`].
pub const ERROR_TOO_DEEP: &str = "nesting_too_deep";
/// Deepest nesting of arrays and objects a client body may have. Half of
/// `serde_json`'s own recursion limit (128), so this check, not the parser,
/// answers first; no client body comes near it.
pub const MAX_JSON_DEPTH: usize = 64;

/// `Err(`[`ERROR_DUPLICATE_KEY`]`)` when some object in `body`, at any depth,
/// names a key twice. Keys are compared after JSON unescaping, so `"a"` and
/// `"\u0061"` are the same key. `Err(`[`ERROR_TOO_DEEP`]`)` past
/// [`MAX_JSON_DEPTH`]. A body that is not JSON passes: the typed parse
/// reports it, with its own message.
pub fn refuse_duplicate_keys(body: &[u8]) -> Result<(), &'static str> {
    let found = Cell::new(None);
    let mut de = serde_json::Deserializer::from_slice(body);
    let walked = Walk {
        depth: 0,
        found: &found,
    }
    .deserialize(&mut de);
    match (walked, found.get()) {
        (_, Some(problem)) => Err(problem),
        _ => Ok(()),
    }
}

struct Walk<'a> {
    depth: usize,
    found: &'a Cell<Option<&'static str>>,
}

impl<'a> Walk<'a> {
    fn below<E: serde::de::Error>(&self) -> Result<Walk<'a>, E> {
        if self.depth >= MAX_JSON_DEPTH {
            self.found.set(Some(ERROR_TOO_DEEP));
            return Err(E::custom(ERROR_TOO_DEEP));
        }
        Ok(Walk {
            depth: self.depth + 1,
            found: self.found,
        })
    }
}

impl<'de> DeserializeSeed<'de> for Walk<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(self.below()?)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut keys = HashSet::new();
        // `String`: the key as unescaped, whatever its spelling in the body.
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                self.found.set(Some(ERROR_DUPLICATE_KEY));
                return Err(A::Error::custom(ERROR_DUPLICATE_KEY));
            }
            map.next_value_seed(self.below()?)?;
        }
        Ok(())
    }
}
