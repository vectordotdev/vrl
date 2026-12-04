use std::borrow::Cow;

use crate::value::{Value, ValueRegex, kind::Collection};
use bytes::Bytes;
use chrono::{DateTime, Utc};

use crate::compiler::{
    Expression,
    expression::{Container, Expr, Variant},
    value::{Kind, ObjectMap, ValueError},
};

/// Create a boxed [`Expression`] trait object from a given `Value`.
///
/// Supports the same format as the [`value`](`crate::value::value`) macro.
#[macro_export]
macro_rules! expr {
    ($($v:tt)*) => {{
        let value = $crate::value!($($v)*);
        $crate::compiler::value::VrlValueConvert::into_expression(value)
    }};
}

/// Conversion methods also available as inherent methods on [`Value`].
///
/// This trait is retained for qualified calls and generic bounds. Callers working
/// with `Value` directly do not need to import it.
#[allow(clippy::module_name_repetitions, clippy::missing_errors_doc)]
pub trait VrlValueConvert: Sized {
    /// Convert a given [`Value`] into a [`Expression`] trait object.
    fn into_expression(self) -> Box<dyn Expression>;

    fn try_integer(self) -> Result<i64, ValueError>;
    fn try_float(self) -> Result<f64, ValueError>;
    fn try_bytes(self) -> Result<Bytes, ValueError>;
    fn try_boolean(self) -> Result<bool, ValueError>;
    fn try_regex(self) -> Result<ValueRegex, ValueError>;
    fn try_null(self) -> Result<(), ValueError>;
    fn try_array(self) -> Result<Vec<Value>, ValueError>;
    fn try_object(self) -> Result<ObjectMap, ValueError>;
    fn try_timestamp(self) -> Result<DateTime<Utc>, ValueError>;

    fn try_into_i64(&self) -> Result<i64, ValueError>;
    fn try_into_f64(&self) -> Result<f64, ValueError>;

    fn try_bytes_utf8_lossy(&self) -> Result<Cow<'_, str>, ValueError>;
}

impl VrlValueConvert for Value {
    fn into_expression(self) -> Box<dyn Expression> {
        Value::into_expression(self)
    }

    fn try_integer(self) -> Result<i64, ValueError> {
        Value::try_integer(self)
    }

    fn try_float(self) -> Result<f64, ValueError> {
        Value::try_float(self)
    }

    fn try_bytes(self) -> Result<Bytes, ValueError> {
        Value::try_bytes(self)
    }

    fn try_boolean(self) -> Result<bool, ValueError> {
        Value::try_boolean(self)
    }

    fn try_regex(self) -> Result<ValueRegex, ValueError> {
        Value::try_regex(self)
    }

    fn try_null(self) -> Result<(), ValueError> {
        Value::try_null(self)
    }

    fn try_array(self) -> Result<Vec<Value>, ValueError> {
        Value::try_array(self)
    }

    fn try_object(self) -> Result<ObjectMap, ValueError> {
        Value::try_object(self)
    }

    fn try_timestamp(self) -> Result<DateTime<Utc>, ValueError> {
        Value::try_timestamp(self)
    }

    fn try_into_i64(&self) -> Result<i64, ValueError> {
        Value::try_into_i64(self)
    }

    fn try_into_f64(&self) -> Result<f64, ValueError> {
        Value::try_into_f64(self)
    }

    fn try_bytes_utf8_lossy(&self) -> Result<Cow<'_, str>, ValueError> {
        Value::try_bytes_utf8_lossy(self)
    }
}

// These methods depend on compiler types, while Value also supports value-only builds.
impl Value {
    /// Converts this value into a boxed [`Expression`].
    pub fn into_expression(self) -> Box<dyn Expression> {
        Box::new(Expr::from(self))
    }

    /// Consumes the value, returning its integer.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not an integer.
    pub fn try_integer(self) -> Result<i64, ValueError> {
        match self {
            Value::Integer(v) => Ok(v),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::integer(),
            }),
        }
    }

    /// Returns an integer, casting floats using Rust's numeric cast semantics.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is neither an integer nor a float.
    pub fn try_into_i64(&self) -> Result<i64, ValueError> {
        match self {
            Value::Integer(v) => Ok(*v),
            #[allow(clippy::cast_possible_truncation)]
            Value::Float(v) => Ok(v.into_inner() as i64),
            _ => Err(ValueError::Coerce(self.kind(), Kind::integer())),
        }
    }

    /// Consumes the value, returning its float.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not a float.
    pub fn try_float(self) -> Result<f64, ValueError> {
        match self {
            Value::Float(v) => Ok(v.into_inner()),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::float(),
            }),
        }
    }

    /// Returns a float, casting integers to floats.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is neither an integer nor a float.
    pub fn try_into_f64(&self) -> Result<f64, ValueError> {
        match self {
            #[allow(clippy::cast_precision_loss)]
            Value::Integer(v) => Ok(*v as f64),
            Value::Float(v) => Ok(v.into_inner()),
            _ => Err(ValueError::Coerce(self.kind(), Kind::float())),
        }
    }

    /// Consumes a byte buffer or UTF-8 string, returning its bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not a byte buffer or UTF-8 string.
    pub fn try_bytes(self) -> Result<Bytes, ValueError> {
        match self {
            Value::Bytes(v) => Ok(v),
            Value::String(v) => Ok(v.into_bytes()),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::bytes(),
            }),
        }
    }

    /// Borrows UTF-8 text when possible, replacing invalid UTF-8 with replacement characters.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not a byte buffer or UTF-8 string.
    pub fn try_bytes_utf8_lossy(&self) -> Result<Cow<'_, str>, ValueError> {
        self.to_str_lossy().ok_or(ValueError::Expected {
            got: self.kind(),
            expected: Kind::bytes(),
        })
    }

    /// Consumes the value, returning its boolean.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not a boolean.
    pub fn try_boolean(self) -> Result<bool, ValueError> {
        match self {
            Value::Boolean(v) => Ok(v),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::boolean(),
            }),
        }
    }

    /// Consumes the value, returning its regular expression.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not a regular expression.
    pub fn try_regex(self) -> Result<ValueRegex, ValueError> {
        match self {
            Value::Regex(v) => Ok(v),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::regex(),
            }),
        }
    }

    /// Consumes the value, returning unit if it is null.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not null.
    pub fn try_null(self) -> Result<(), ValueError> {
        match self {
            Value::Null => Ok(()),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::null(),
            }),
        }
    }

    /// Consumes the value, returning its array.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not an array.
    pub fn try_array(self) -> Result<Vec<Value>, ValueError> {
        match self {
            Value::Array(v) => Ok(v),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::array(Collection::any()),
            }),
        }
    }

    /// Consumes the value, returning its object.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not an object.
    pub fn try_object(self) -> Result<ObjectMap, ValueError> {
        match self {
            Value::Object(v) => Ok(v),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::object(Collection::any()),
            }),
        }
    }

    /// Consumes the value, returning its timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is not a timestamp.
    pub fn try_timestamp(self) -> Result<DateTime<Utc>, ValueError> {
        match self {
            Value::Timestamp(v) => Ok(v),
            _ => Err(ValueError::Expected {
                got: self.kind(),
                expected: Kind::timestamp(),
            }),
        }
    }
}

/// Converts from an `Expr` into a `Value`. This is only possible if the expression represents
/// static values - `Literal`s and `Container`s containing `Literal`s.
/// The error returns the expression back so it can be used in the error report.
impl TryFrom<Expr> for Value {
    type Error = Expr;

    fn try_from(expr: Expr) -> Result<Self, Self::Error> {
        match expr {
            Expr::Literal(literal) => Ok(literal.to_value()),
            Expr::Container(Container {
                variant: Variant::Object(object),
            }) => Ok(Value::Object(
                object
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), value.clone().try_into()?)))
                    .collect::<Result<_, Self::Error>>()?,
            )),
            Expr::Container(Container {
                variant: Variant::Array(array),
            }) => Ok(Value::Array(
                array
                    .iter()
                    .map(|value| value.clone().try_into())
                    .collect::<Result<_, _>>()?,
            )),
            expr => Err(expr),
        }
    }
}
