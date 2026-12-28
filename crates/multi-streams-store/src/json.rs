//! Reading JSON that may hold anything, by the original's rules: a value of the wrong type or
//! range counts as not there.

use std::path::{Path, PathBuf};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::progress::LARGEST_SAVED;
use multi_streams_types::state::UnixMillis;
use serde_json::{Map, Value};

pub(crate) type Object = Map<String, Value>;

/// A whole number from 0 to [`LARGEST_SAVED`]. JSON makes no difference between 1 and 1.0.
pub(crate) fn count(value: &Value) -> Option<u64> {
    let number = match value.as_u64() {
        Some(number) => number,
        None => {
            let number = value.as_f64()?;
            let whole = number.fract() == 0.0 && (0.0..=LARGEST_SAVED as f64).contains(&number);
            // Checked, so the cast loses nothing.
            whole.then_some(number as u64)?
        }
    };
    (number <= LARGEST_SAVED).then_some(number)
}

/// A whole number of milliseconds in the range JavaScript has dates for.
pub(crate) fn millis(value: &Value) -> Option<UnixMillis> {
    const LAST: f64 = 8.64e15;
    let number = value.as_f64()?;
    // In range, so the cast only drops a fraction.
    (-LAST..=LAST)
        .contains(&number)
        .then_some(number as UnixMillis)
}

pub(crate) trait Fields {
    fn count(&self, key: &str) -> Option<u64>;
    fn small_count(&self, key: &str) -> Option<u32>;
    fn millis(&self, key: &str) -> Option<UnixMillis>;
    /// A speed: finite and not negative.
    fn speed(&self, key: &str) -> Option<f64>;
    fn text(&self, key: &str) -> Option<&str>;
    fn owned(&self, key: &str) -> Option<String>;
    fn flag(&self, key: &str) -> Option<bool>;
    fn object(&self, key: &str) -> Option<&Object>;
    fn list(&self, key: &str) -> Option<&[Value]>;
    /// The strings of a list; anything else in it is left out.
    fn texts(&self, key: &str) -> Vec<String>;
    /// A path from the root of a drive or share.
    fn full_path(&self, key: &str) -> Option<PathBuf>;
}

impl Fields for Object {
    fn count(&self, key: &str) -> Option<u64> {
        count(self.get(key)?)
    }

    fn small_count(&self, key: &str) -> Option<u32> {
        self.count(key)?.try_into().ok()
    }

    fn millis(&self, key: &str) -> Option<UnixMillis> {
        millis(self.get(key)?)
    }

    fn speed(&self, key: &str) -> Option<f64> {
        self.get(key)?
            .as_f64()
            .filter(|speed| speed.is_finite() && *speed >= 0.0)
    }

    fn text(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    fn owned(&self, key: &str) -> Option<String> {
        self.text(key).map(str::to_owned)
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.get(key)?.as_bool()
    }

    fn object(&self, key: &str) -> Option<&Object> {
        self.get(key)?.as_object()
    }

    fn list(&self, key: &str) -> Option<&[Value]> {
        self.get(key)?.as_array().map(Vec::as_slice)
    }

    fn texts(&self, key: &str) -> Vec<String> {
        let texts = self.list(key).unwrap_or_default().iter();
        texts.filter_map(Value::as_str).map(str::to_owned).collect()
    }

    fn full_path(&self, key: &str) -> Option<PathBuf> {
        self.text(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }
}

/// Sets a field, or leaves it out.
pub(crate) fn put(object: &mut Object, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        object.insert(key.to_owned(), value.into());
    }
}

/// A path as JSON text. The few Windows allows that aren't Unicode can't be written.
pub(crate) fn path_text(path: &Path) -> Result<&str, Error> {
    path.to_str().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidRequest,
            "This folder’s name has characters that can’t be saved. Choose another folder.",
        )
    })
}

/// Pairs each value of an enum with its name in the files, both ways.
macro_rules! names {
    ($name_of:ident, $from_name:ident, $type:ty, $($value:path => $name:literal),+ $(,)?) => {
        pub(crate) const fn $name_of(value: $type) -> &'static str {
            match value { $($value => $name),+ }
        }
        pub(crate) fn $from_name(name: &str) -> Option<$type> {
            match name { $($name => Some($value),)+ _ => None }
        }
    };
}
pub(crate) use names;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_are_taken_as_the_original_took_them() {
        for (value, expected) in [
            (json!(0), Some(0)),
            (json!(-0.0), Some(0)),
            (json!(3.0), Some(3)),
            (json!(LARGEST_SAVED), Some(LARGEST_SAVED)),
            (json!(LARGEST_SAVED + 1), None),
            (json!(9.007_199_254_740_992e15), None),
            (json!(u64::MAX), None),
            (json!(1e300), None),
            (json!(-1), None),
            (json!(1.5), None),
            // What the original's JSON has for NaN and Infinity.
            (json!(f64::NAN), None),
            (json!(null), None),
            (json!("3"), None),
            (json!([3]), None),
            (json!(true), None),
        ] {
            assert_eq!(count(&value), expected, "{value}");
        }
        assert_eq!(millis(&json!(-5)), Some(-5));
        assert_eq!(millis(&json!(5.9)), Some(5));
        assert_eq!(millis(&json!(8.7e15)), None);
        assert_eq!(millis(&json!("5")), None);
    }
}
