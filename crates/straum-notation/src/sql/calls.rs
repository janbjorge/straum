//! The function calls both walks read. A call is checked for every option
//! Straum SQL has no use for before its arguments are read; its name is
//! found in any case, then refused unless lowercase. `buckets` is the one
//! call a view and an ask both write: a view's names its time and every
//! width kept, an ask's a wider width to read it at. Both read the call
//! and its widths here, so each refuses the same things in the same words.
//! `keep('<width>', '<duration>')` stands in for a width of a view's
//! `buckets`, keeping that width only for the duration; anywhere else it
//! is refused, naming the one place it goes.

use sqlparser::ast as sql;
use straum_domain::{Retention, UNITS, Width};

use super::{Reported, Walker, all_digits, has_ascii_uppercase, line};

/// The function a view's time is written with, and an ask's wider width.
pub(super) const BUCKETS: &str = "buckets";

/// The calls that other databases bucket a time with, each refused with
/// the `buckets` to write.
const OTHER_BUCKET_CALLS: [&str; 3] = ["date_bin", "date_trunc", "time_bucket"];

/// The call that keeps a width of a view's `buckets` only for a time.
pub(super) const KEEP: &str = "keep";

/// How `keep` is written.
const KEEP_FORM: &str = "keep('<width>', '<duration>')";

/// What to write for a width that can't be read.
const WIDTH_FORM: &str = "use '<n> seconds|minutes|hours|days'";

/// A width a view's `buckets` keeps.
pub(super) enum KeptWidth {
    ForGood(Width),
    ForATime(Retention),
}

/// A call's arguments and how it treats them.
// Borrows from the tree, which outlives the walk.
pub(super) struct Call<'tree> {
    pub(super) arguments: &'tree [sql::FunctionArg],
    pub(super) distinct: bool,
    pub(super) within_group: &'tree [sql::OrderByExpr],
}

impl Walker {
    /// The arguments of a `buckets` call, after refusing FILTER, DISTINCT
    /// and anything else a plain call refuses.
    // Borrows the arguments from the tree, which outlives the walk.
    pub(super) fn buckets_arguments<'tree>(
        &mut self,
        function: &'tree sql::Function,
    ) -> Result<&'tree [sql::FunctionArg], Reported> {
        self.width_call_arguments(function, BUCKETS)
    }

    /// The arguments of a call to `name`, `buckets` or `keep`, after
    /// refusing FILTER, DISTINCT and anything else a plain call refuses.
    // Borrows the arguments from the tree, which outlives the walk.
    fn width_call_arguments<'tree>(
        &mut self,
        function: &'tree sql::Function,
        name: &str,
    ) -> Result<&'tree [sql::FunctionArg], Reported> {
        if function.filter.is_some() {
            self.not_in_subset(line(function), &format!("FILTER on {name}"));
        }
        let Call {
            arguments,
            distinct,
            ..
        } = self.call(function)?;
        self.require_lowercase_name(function);
        if distinct {
            self.not_in_subset(line(function), &format!("DISTINCT on {name}"));
        }
        Ok(arguments)
    }

    /// A width of a view's `buckets`: `'<n> <unit>'`, kept for good, or
    /// `keep('<width>', '<duration>')`, kept only for the duration.
    pub(super) fn kept_width(&mut self, width: &sql::Expr) -> Result<KeptWidth, Reported> {
        let sql::Expr::Function(function) = width else {
            return Ok(KeptWidth::ForGood(self.bucket_width(width)?));
        };
        if !is_call(function, KEEP) {
            return Ok(KeptWidth::ForGood(self.bucket_width(width)?));
        }
        let arguments = self.width_call_arguments(function, KEEP)?;
        let [
            sql::FunctionArg::Unnamed(sql::FunctionArgExpr::Expr(kept)),
            sql::FunctionArg::Unnamed(sql::FunctionArgExpr::Expr(kept_for)),
        ] = arguments
        else {
            let count = arguments.len();
            let plural = if count == 1 { "" } else { "s" };
            let message = format!("{function} has {count} argument{plural}; write {KEEP_FORM}");
            self.error(line(function), message);
            return Err(Reported);
        };
        let kept = self.bucket_width(kept);
        let kept_for = self.bucket_width(kept_for);
        Ok(KeptWidth::ForATime(Retention {
            width: kept?,
            kept_for: kept_for?,
        }))
    }

    /// Refuses `expression` when it is a `keep` call, which goes only in
    /// place of a view's width; whether it was one.
    pub(super) fn refused_keep(&mut self, expression: &sql::Expr) -> bool {
        let sql::Expr::Function(function) = expression else {
            return false;
        };
        if !is_call(function, KEEP) {
            return false;
        }
        let message =
            format!("keep goes only in a view's buckets, in place of a width: {KEEP_FORM}");
        self.error(line(function), message);
        true
    }

    /// A width a `buckets` call writes, `'<n> <unit>'`; one that can't be
    /// read is reported, saying what to write.
    pub(super) fn bucket_width(&mut self, width: &sql::Expr) -> Result<Width, Reported> {
        match width_literal(width) {
            Ok(parsed) => Ok(parsed),
            Err(fix) => {
                self.error(line(width), format!("bucket width {width}: {fix}"));
                Err(Reported)
            }
        }
    }

    /// A function Straum SQL lists, found in any case, is named in
    /// lowercase as every name is: `COUNT` is refused, saying `count`.
    pub(super) fn require_lowercase_name(&mut self, function: &sql::Function) {
        let Some(written) = function_name(function) else {
            return;
        };
        if has_ascii_uppercase(written) {
            let lower = written.to_ascii_lowercase();
            self.error(
                line(function),
                format!("{written}: write names in lowercase, {lower}"),
            );
        }
    }

    /// The arguments of a plain call `name(args)`, after rejecting
    /// anything else about the call.
    // Borrows the arguments from the tree, which outlives the walk.
    pub(super) fn call<'tree>(
        &mut self,
        function: &'tree sql::Function,
    ) -> Result<Call<'tree>, Reported> {
        let call = self.ordered_call(function)?;
        self.reject_node_if_present(function, !call.within_group.is_empty(), "WITHIN GROUP");
        Ok(call)
    }

    /// As [`Walker::call`], with what `WITHIN GROUP (ORDER BY ...)` lists,
    /// for the aggregates that take it, `percentile_disc` and `mode`.
    // Borrows the arguments from the tree, which outlives the walk.
    pub(super) fn ordered_call<'tree>(
        &mut self,
        function: &'tree sql::Function,
    ) -> Result<Call<'tree>, Reported> {
        let sql::Function {
            name: _,
            uses_odbc_syntax,
            parameters,
            args,
            within_group,
            filter: _,
            null_treatment,
            over,
        } = function;
        self.reject_node_if_present(function, *uses_odbc_syntax, "ODBC call syntax");
        self.reject_node_if_present(
            function,
            !matches!(parameters, sql::FunctionArguments::None),
            "function parameters",
        );
        self.reject_node_if_present(
            function,
            null_treatment.is_some(),
            "IGNORE or RESPECT NULLS",
        );
        self.reject_node_if_present(function, over.is_some(), "a window function (OVER)");
        let sql::FunctionArguments::List(sql::FunctionArgumentList {
            duplicate_treatment,
            args,
            clauses,
        }) = args
        else {
            self.refuse(line(function), "function call", function);
            return Err(Reported);
        };
        self.reject_node_if_present(
            function,
            !clauses.is_empty(),
            "ORDER BY or LIMIT inside a call",
        );
        let distinct = match duplicate_treatment {
            None => false,
            Some(sql::DuplicateTreatment::Distinct) => true,
            Some(sql::DuplicateTreatment::All) => {
                self.not_in_subset(line(function), "ALL inside a call");
                false
            }
        };
        Ok(Call {
            arguments: args,
            distinct,
            within_group,
        })
    }
}

/// Whether the call is to the function `name`, in any case, so a name
/// in capitals is refused as itself and not as some other call.
pub(super) fn is_call(function: &sql::Function, name: &str) -> bool {
    match function_name(function) {
        Some(written) => written.eq_ignore_ascii_case(name),
        None => false,
    }
}

/// The name in `OTHER_BUCKET_CALLS` that `function` calls, if any.
pub(super) fn other_bucket_call(function: &sql::Function) -> Option<&'static str> {
    for name in OTHER_BUCKET_CALLS {
        if is_call(function, name) {
            return Some(name);
        }
    }
    None
}

/// A call's name, when it is one unquoted word.
pub(super) fn function_name(function: &sql::Function) -> Option<&str> {
    match function.name.0.as_slice() {
        [sql::ObjectNamePart::Identifier(identifier)] if identifier.quote_style.is_none() => {
            Some(&identifier.value)
        }
        _ => None,
    }
}

/// `'<n> <unit>'`, a width as a view's and an ask's `buckets` write it.
fn width_literal(width: &sql::Expr) -> Result<Width, String> {
    let sql::Expr::Value(sql::ValueWithSpan {
        value: sql::Value::SingleQuotedString(text),
        span: _,
    }) = width
    else {
        return Err(WIDTH_FORM.into());
    };
    parse_width(text)
}

/// A width `'<n> <unit>'`, written one way: `n` plain digits, the
/// largest unit that divides it, singular for one. `Err` says what to
/// write instead.
fn parse_width(text: &str) -> Result<Width, String> {
    let mut parts = text.split_whitespace();
    let (Some(count_text), Some(unit_text), None) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(WIDTH_FORM.into());
    };
    let name = unit_text.strip_suffix('s').unwrap_or(unit_text);
    let mut scale = None;
    for candidate in UNITS {
        if candidate.name == name {
            scale = Some(candidate.seconds);
            break;
        }
    }
    let (Some(scale), true) = (scale, !count_text.is_empty() && all_digits(count_text)) else {
        return Err(WIDTH_FORM.into());
    };
    let Ok(count) = count_text.parse::<u32>() else {
        return Err(WIDTH_FORM.into());
    };
    // No spelling of a zero width is kept, so none is offered.
    if count == 0 {
        return Err(WIDTH_FORM.into());
    }
    let Some(seconds) = count.checked_mul(scale) else {
        return Err(WIDTH_FORM.into());
    };
    let width = Width { seconds };
    if !is_canonical_width(text, count_text, unit_text, name, count, scale, seconds) {
        return Err(format!("write '{width}'"));
    }
    Ok(width)
}

/// Whether `text` is already written in the canonical `Width::fmt` form.
fn is_canonical_width(
    text: &str,
    count_text: &str,
    unit_text: &str,
    name: &str,
    count: u32,
    scale: u32,
    seconds: u32,
) -> bool {
    let one_space = text.len() == count_text.len() + 1 + unit_text.len()
        && text.as_bytes()[count_text.len()] == b' ';
    let plural_fits = (count == 1) == (unit_text.len() == name.len());
    if !one_space || !plural_fits || count_text.starts_with('0') {
        return false;
    }
    let mut largest = scale;
    for candidate in UNITS {
        if seconds.is_multiple_of(candidate.seconds) {
            largest = candidate.seconds;
            break;
        }
    }
    largest == scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_width_accepts_canonical_and_refuses_non_canonical_forms() {
        let canonical = [
            ("1 second", 1),
            ("30 seconds", 30),
            ("1 minute", 60),
            ("15 minutes", 900),
            ("1 hour", 3_600),
            ("2 hours", 7_200),
            ("1 day", 86_400),
            ("7 days", 604_800),
        ];
        for (text, seconds) in canonical {
            assert_eq!(parse_width(text), Ok(Width { seconds }), "{text}");
        }
        let non_canonical = [
            ("60 seconds", "write '1 minute'"),
            ("60 minutes", "write '1 hour'"),
            ("24 hours", "write '1 day'"),
            ("1 hours", "write '1 hour'"),
            ("2 hour", "write '2 hours'"),
            ("01 hour", "write '1 hour'"),
            (" 1 hour", "write '1 hour'"),
            ("1 hour ", "write '1 hour'"),
            ("1  hour", "write '1 hour'"),
            ("1\thour", "write '1 hour'"),
        ];
        for (text, expected) in non_canonical {
            assert_eq!(parse_width(text), Err(expected.to_owned()), "{text:?}");
        }
        for invalid in [
            "",
            "1",
            "1 hour extra",
            "0 hours",
            "-1 hour",
            "1 week",
            "999999999 days",
        ] {
            assert_eq!(
                parse_width(invalid),
                Err(WIDTH_FORM.to_owned()),
                "{invalid:?}"
            );
        }
    }
}
