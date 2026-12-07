//! Single-source-of-truth string mapping macro for `Copy` enums, generating
//! formatting and parsing from one declaration.

/// Error returned when parsing an unrecognized enum variant name.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown {what}: {name:?}")]
pub struct Unknown {
    /// Human-readable category name (for example, `"role"`).
    pub what: &'static str,
    /// Unrecognized input string.
    pub name: String,
}

/// Implements `ALL`, `as_str`, `FromStr` (with [`Unknown`] error), and
/// `Display` for a `Copy` enum.
#[macro_export]
macro_rules! names {
    ($type:ty, $what:literal, { $($variant:ident => $name:literal),+ $(,)? }) => {
        impl $type {
            /// All variants in declaration order.
            pub const ALL: [Self; $crate::names!(@count $($variant)+)] = [$(Self::$variant),+];

            /// Canonical serialized string name for this variant.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }

        impl ::core::str::FromStr for $type {
            type Err = $crate::names::Unknown;

            fn from_str(name: &str) -> ::core::result::Result<Self, Self::Err> {
                match name {
                    $($name => Ok(Self::$variant),)+
                    _ => Err($crate::names::Unknown {
                        what: $what,
                        name: name.to_owned(),
                    }),
                }
            }
        }

        impl ::core::fmt::Display for $type {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.pad(self.as_str())
            }
        }
    };
    (@count $($variant:ident)+) => {
        <[()]>::len(&[$($crate::names!(@unit $variant)),+])
    };
    (@unit $variant:ident) => {
        ()
    };
}

#[cfg(test)]
mod tests {
    use serde::Serialize;

    use crate::message::{MediaKind, Platform, Role};

    /// Verifies that serde JSON serialization matches the canonical column names.
    #[test]
    fn serde_and_the_columns_name_them_alike() {
        fn alike<T>(all: &[T], as_str: fn(T) -> &'static str)
        where
            T: Copy + PartialEq + std::fmt::Debug + Serialize + std::str::FromStr,
        {
            for &one in all {
                assert_eq!(serde_json::to_value(one).unwrap(), as_str(one));
                assert_eq!(as_str(one).parse().ok(), Some(one));
            }
        }
        alike(&Role::ALL, Role::as_str);
        alike(&Platform::ALL, Platform::as_str);
        alike(&MediaKind::ALL, MediaKind::as_str);
        assert_eq!(
            "boss".parse::<Role>().unwrap_err().to_string(),
            r#"unknown role: "boss""#
        );
    }
}
