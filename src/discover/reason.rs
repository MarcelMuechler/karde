//! On-demand diagnostics for raw events (#398, #404).

use std::fmt;

use crate::model::ModelError;

/// Why an event stayed raw. Use [`RawReason::code`] for reports and Display for people.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum RawReason {
    NoSchema,
    OverLimit,
    InvalidEncoding,
    /// An empty or whitespace-only line.
    Blank,
    Multiline,
    Schema(ModelError),
    UnknownFields,
    InactiveLayout,
    Unrecognized,
    MultipleSchemas,
}

impl RawReason {
    /// Stable machine-readable category. Consumers should allow future codes.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoSchema => "no_schema",
            Self::OverLimit => "over_limit",
            Self::InvalidEncoding => "invalid_encoding",
            Self::Blank => "blank",
            Self::Multiline => "multiline",
            Self::Schema(ModelError::MissingRequired(_)) => "missing_required",
            Self::Schema(ModelError::TypeMismatch(_)) => "type_mismatch",
            Self::Schema(_) => "unknown",
            Self::UnknownFields => "unknown_fields",
            Self::InactiveLayout => "inactive_layout",
            Self::Unrecognized => "unrecognized",
            Self::MultipleSchemas => "multiple_schemas",
        }
    }
}

impl fmt::Display for RawReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoSchema => "no format detected",
            Self::OverLimit => "line over the analysis limit",
            Self::InvalidEncoding => "line is invalid in the encoding",
            Self::Blank => "blank line",
            Self::Multiline => "part of a multiline record that did not fit",
            Self::Schema(error) => return error.fmt(f),
            Self::UnknownFields => "fields the schema does not have",
            Self::InactiveLayout => "fits a schema, but not at this position",
            Self::Unrecognized => "not recognized by the parser",
            Self::MultipleSchemas => "several schemas read it, none fits",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_do_not_depend_on_field_names_or_error_text() {
        for (reason, code) in [
            (RawReason::NoSchema, "no_schema"),
            (RawReason::OverLimit, "over_limit"),
            (RawReason::InvalidEncoding, "invalid_encoding"),
            (RawReason::Blank, "blank"),
            (RawReason::Multiline, "multiline"),
            (
                RawReason::Schema(ModelError::MissingRequired("user".into())),
                "missing_required",
            ),
            (
                RawReason::Schema(ModelError::TypeMismatch("id".into())),
                "type_mismatch",
            ),
            (RawReason::Schema(ModelError::UnknownSchema(7)), "unknown"),
            (RawReason::UnknownFields, "unknown_fields"),
            (RawReason::InactiveLayout, "inactive_layout"),
            (RawReason::Unrecognized, "unrecognized"),
            (RawReason::MultipleSchemas, "multiple_schemas"),
        ] {
            assert_eq!(reason.code(), code);
        }
    }
}
