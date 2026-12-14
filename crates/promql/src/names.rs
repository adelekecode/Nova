/// The version of Prometheus whose language this crate follows.
///
/// It only changes together with [`KNOWN`], the tests, and the documentation.
pub const PROMETHEUS_VERSION: &str = "3.17.0";

/// Something that Prometheus knows by name.
#[derive(Debug, PartialEq, Eq)]
pub struct Known {
    /// How it is written in a query. For [`Kind::Form`], how it is called.
    pub name: &'static str,
    /// What it is.
    pub kind: Kind,
    /// Whether Nova supports it.
    pub supported: bool,
}

/// What a name stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A function, such as `rate`.
    Function,
    /// An aggregation over series, such as `sum`.
    Aggregation,
    /// An operator between two expressions, such as `+`.
    Operator,
    /// A word that changes what is next to it, such as `offset`.
    Modifier,
    /// A way of writing something that has no name of its own.
    Form,
}

/// Every name that Prometheus [`PROMETHEUS_VERSION`] knows, also those that it only knows if
/// experimental functions are on.
pub static KNOWN: &[Known] = &[
    missing(Kind::Function, "abs"),
    missing(Kind::Function, "absent"),
    missing(Kind::Function, "absent_over_time"),
    missing(Kind::Function, "acos"),
    missing(Kind::Function, "acosh"),
    missing(Kind::Function, "asin"),
    missing(Kind::Function, "asinh"),
    missing(Kind::Function, "atan"),
    missing(Kind::Function, "atanh"),
    supported(Kind::Function, "avg_over_time"),
    missing(Kind::Function, "ceil"),
    missing(Kind::Function, "changes"),
    missing(Kind::Function, "clamp"),
    missing(Kind::Function, "clamp_max"),
    missing(Kind::Function, "clamp_min"),
    missing(Kind::Function, "cos"),
    missing(Kind::Function, "cosh"),
    supported(Kind::Function, "count_over_time"),
    missing(Kind::Function, "day_of_month"),
    missing(Kind::Function, "day_of_week"),
    missing(Kind::Function, "day_of_year"),
    missing(Kind::Function, "days_in_month"),
    missing(Kind::Function, "deg"),
    supported(Kind::Function, "delta"),
    missing(Kind::Function, "deriv"),
    missing(Kind::Function, "double_exponential_smoothing"),
    missing(Kind::Function, "end"),
    missing(Kind::Function, "exp"),
    missing(Kind::Function, "first_over_time"),
    missing(Kind::Function, "floor"),
    missing(Kind::Function, "histogram_avg"),
    missing(Kind::Function, "histogram_count"),
    missing(Kind::Function, "histogram_fraction"),
    missing(Kind::Function, "histogram_quantile"),
    missing(Kind::Function, "histogram_quantiles"),
    missing(Kind::Function, "histogram_stddev"),
    missing(Kind::Function, "histogram_stdvar"),
    missing(Kind::Function, "histogram_sum"),
    missing(Kind::Function, "hour"),
    missing(Kind::Function, "idelta"),
    supported(Kind::Function, "increase"),
    missing(Kind::Function, "info"),
    missing(Kind::Function, "integral"),
    supported(Kind::Function, "irate"),
    missing(Kind::Function, "label_join"),
    missing(Kind::Function, "label_replace"),
    supported(Kind::Function, "last_over_time"),
    missing(Kind::Function, "ln"),
    missing(Kind::Function, "log10"),
    missing(Kind::Function, "log2"),
    missing(Kind::Function, "mad_over_time"),
    missing(Kind::Function, "max_of"),
    supported(Kind::Function, "max_over_time"),
    missing(Kind::Function, "min_of"),
    supported(Kind::Function, "min_over_time"),
    missing(Kind::Function, "minute"),
    missing(Kind::Function, "month"),
    missing(Kind::Function, "pi"),
    missing(Kind::Function, "predict_linear"),
    supported(Kind::Function, "present_over_time"),
    supported(Kind::Function, "quantile_over_time"),
    missing(Kind::Function, "rad"),
    missing(Kind::Function, "range"),
    supported(Kind::Function, "rate"),
    missing(Kind::Function, "resets"),
    missing(Kind::Function, "round"),
    missing(Kind::Function, "scalar"),
    missing(Kind::Function, "sgn"),
    missing(Kind::Function, "sin"),
    missing(Kind::Function, "sinh"),
    missing(Kind::Function, "sort"),
    missing(Kind::Function, "sort_by_label"),
    missing(Kind::Function, "sort_by_label_desc"),
    missing(Kind::Function, "sort_desc"),
    missing(Kind::Function, "sqrt"),
    missing(Kind::Function, "start"),
    missing(Kind::Function, "start_timestamp"),
    supported(Kind::Function, "stddev_over_time"),
    supported(Kind::Function, "stdvar_over_time"),
    missing(Kind::Function, "step"),
    supported(Kind::Function, "sum_over_time"),
    missing(Kind::Function, "tan"),
    missing(Kind::Function, "tanh"),
    supported(Kind::Function, "time"),
    missing(Kind::Function, "timestamp"),
    missing(Kind::Function, "ts_of_first_over_time"),
    missing(Kind::Function, "ts_of_last_over_time"),
    missing(Kind::Function, "ts_of_max_over_time"),
    missing(Kind::Function, "ts_of_min_over_time"),
    missing(Kind::Function, "vector"),
    missing(Kind::Function, "year"),
    supported(Kind::Aggregation, "avg"),
    missing(Kind::Aggregation, "bottomk"),
    supported(Kind::Aggregation, "count"),
    missing(Kind::Aggregation, "count_values"),
    missing(Kind::Aggregation, "group"),
    missing(Kind::Aggregation, "limit_ratio"),
    missing(Kind::Aggregation, "limitk"),
    supported(Kind::Aggregation, "max"),
    supported(Kind::Aggregation, "min"),
    missing(Kind::Aggregation, "quantile"),
    missing(Kind::Aggregation, "stddev"),
    missing(Kind::Aggregation, "stdvar"),
    supported(Kind::Aggregation, "sum"),
    missing(Kind::Aggregation, "topk"),
    supported(Kind::Operator, "+"),
    supported(Kind::Operator, "-"),
    supported(Kind::Operator, "*"),
    supported(Kind::Operator, "/"),
    supported(Kind::Operator, "%"),
    supported(Kind::Operator, "^"),
    supported(Kind::Operator, "=="),
    supported(Kind::Operator, "!="),
    supported(Kind::Operator, ">"),
    supported(Kind::Operator, "<"),
    supported(Kind::Operator, ">="),
    supported(Kind::Operator, "<="),
    missing(Kind::Operator, "and"),
    missing(Kind::Operator, "or"),
    missing(Kind::Operator, "unless"),
    missing(Kind::Operator, "atan2"),
    missing(Kind::Operator, "bitand"),
    missing(Kind::Operator, "bitor"),
    missing(Kind::Operator, "bitxor"),
    missing(Kind::Operator, "</"),
    missing(Kind::Operator, ">/"),
    supported(Kind::Modifier, "by"),
    supported(Kind::Modifier, "without"),
    supported(Kind::Modifier, "on"),
    supported(Kind::Modifier, "ignoring"),
    supported(Kind::Modifier, "bool"),
    supported(Kind::Modifier, "offset"),
    missing(Kind::Modifier, "group_left"),
    missing(Kind::Modifier, "group_right"),
    missing(Kind::Modifier, "fill"),
    missing(Kind::Modifier, "fill_left"),
    missing(Kind::Modifier, "fill_right"),
    missing(Kind::Modifier, "@"),
    missing(Kind::Modifier, "anchored"),
    missing(Kind::Modifier, "smoothed"),
    missing(Kind::Form, "subqueries"),
    missing(Kind::Form, "calculated durations"),
    missing(Kind::Form, "strings as values"),
    missing(Kind::Form, "patterns with \\Q"),
    missing(Kind::Form, "patterns with \\p"),
];

const fn supported(kind: Kind, name: &'static str) -> Known {
    Known {
        name,
        kind,
        supported: true,
    }
}

const fn missing(kind: Kind, name: &'static str) -> Known {
    Known {
        name,
        kind,
        supported: false,
    }
}

/// Finds something that Prometheus knows.
pub fn find(kind: Kind, name: &str) -> Option<&'static Known> {
    KNOWN
        .iter()
        .find(|known| known.kind == kind && known.name == name)
}
