use nova_engine::{Hint, Metrics, SeriesFilter};
use nova_promql::{CompiledSelector, Selector};
use nova_types::SeriesKey;

/// Calls a function with what the engine needs to find the series of some selectors.
///
/// The engine doesn't know the rules for selecting. It gets a function that decides about a series, and hints where to
/// look for them. With `metrics`, only series of the metrics that it accepts fit, as if there were no others.
pub fn with_filters<T>(
    selectors: &[&Selector],
    metrics: Option<Metrics<'_>>,
    use_them: impl FnOnce(&[SeriesFilter]) -> T,
) -> T {
    let compiled: Vec<_> = selectors
        .iter()
        .map(|selector| selector.compile())
        .collect();
    let allowed = move |name: &str| metrics.is_none_or(|metrics| metrics(name));
    let fits: Vec<_> = compiled
        .iter()
        .map(|selector| {
            move |series: &SeriesKey| allowed(series.metric.as_str()) && fits(selector)(series)
        })
        .collect();
    let names: Vec<_> = compiled
        .iter()
        .map(|selector| move |name: &str| allowed(name) && fits_metric(selector)(name))
        .collect();
    let hints = selectors.iter().zip(&names).map(|(selector, name)| {
        let known = selector.conditions.iter().filter_map(|condition| {
            let values = condition.values()?;
            Some(if condition.is_of_metric() {
                Hint::Metrics(values)
            } else {
                Hint::Label(&condition.label, values)
            })
        });
        let mut hints: Vec<_> = known.collect();
        hints.push(Hint::MetricNames(name));
        hints
    });
    let hints: Vec<Vec<Hint>> = hints.collect();
    let filters = hints.iter().zip(&fits);
    let filters: Vec<_> = filters
        .map(|(hints, fits)| SeriesFilter { hints, fits })
        .collect();
    use_them(&filters)
}

fn fits(selector: &CompiledSelector<'_>) -> impl Fn(&SeriesKey) -> bool {
    |series| selector.matches(series)
}

fn fits_metric(selector: &CompiledSelector<'_>) -> impl Fn(&str) -> bool {
    |name| selector.matches_metric(name)
}
