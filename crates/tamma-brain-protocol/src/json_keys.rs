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
/// The bad-request message for a body the walk could not read to its end:
/// not JSON, a number out of range, or data after the value. The typed
/// parse could still take a part the walk never looked at, so it is refused.
pub const ERROR_INVALID_JSON: &str = "invalid_json";
/// Deepest nesting of arrays and objects a client body may have. Half of
/// `serde_json`'s own recursion limit (128), so this check, not the parser,
/// answers first; no client body comes near it.
pub const MAX_JSON_DEPTH: usize = 64;

/// Why [`refuse_list`] refuses a body.
pub const ERROR_NOT_AN_OBJECT: &str = "the body must be a JSON object";

/// `Err(`[`ERROR_DUPLICATE_KEY`]`)` when some object in `body`, at any depth,
/// names a key twice. Keys are compared after JSON unescaping, so `"a"` and
/// `"\u0061"` are the same key. `Err(`[`ERROR_TOO_DEEP`]`)` past
/// [`MAX_JSON_DEPTH`] containers, empty or not. `Err(`[`ERROR_INVALID_JSON`]`)`
/// for any body the walk does not finish: only a body read whole is known
/// to have no repeat.
pub fn refuse_duplicate_keys(body: &[u8]) -> Result<(), &'static str> {
    let found = Cell::new(None);
    let mut de = serde_json::Deserializer::from_slice(body);
    let walked = Walk {
        depth: 0,
        found: &found,
    }
    .deserialize(&mut de)
    .and_then(|()| de.end());
    match (walked, found.get()) {
        (_, Some(problem)) => Err(problem),
        (Err(_), None) => Err(ERROR_INVALID_JSON),
        (Ok(()), None) => Ok(()),
    }
}

/// `Err(`[`ERROR_NOT_AN_OBJECT`]`)` for a body that is a list. Serde's derived
/// structs also read a list of their fields in order, with defaults for the
/// ones left out; every body of this protocol is an object.
pub fn refuse_list(body: &[u8]) -> Result<(), &'static str> {
    if body.trim_ascii_start().first() == Some(&b'[') {
        return Err(ERROR_NOT_AN_OBJECT);
    }
    Ok(())
}

/// The walk at one level: `depth` containers are open around it.
#[derive(Clone, Copy)]
struct Walk<'a> {
    depth: usize,
    found: &'a Cell<Option<&'static str>>,
}

impl<'a> Walk<'a> {
    /// The walk inside a container opened here: refused past
    /// [`MAX_JSON_DEPTH`], whether or not the container holds anything.
    fn enter<E: serde::de::Error>(self) -> Result<Walk<'a>, E> {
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
        let inside = self.enter()?;
        while seq.next_element_seed(inside)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let inside = self.enter()?;
        let mut keys = HashSet::new();
        // `String`: the key as unescaped, whatever its spelling in the body.
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                self.found.set(Some(ERROR_DUPLICATE_KEY));
                return Err(A::Error::custom(ERROR_DUPLICATE_KEY));
            }
            map.next_value_seed(inside)?;
        }
        Ok(())
    }
}
