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
                // Not even the series of others are looked at, which would take time.
                Hint::Metrics(values.into_iter().filter(|name| allowed(name)).collect())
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

#[cfg(test)]
mod tests {
    use nova_engine::Hint;
    use nova_promql::{Limits, Node, parse};

    use super::with_filters;

    /// A client who may read only some metrics doesn't make the engine look at the series of others.
    #[test]
    fn metrics_that_are_not_allowed_are_not_looked_at() {
        let Node::Selector(selector) = parse(r#"{__name__=~"open|secret"}"#, &Limits::default())
            .unwrap()
            .node
        else {
            panic!("a selector");
        };
        let open = |name: &str| name == "open";
        let only_open: &dyn Fn(&str) -> bool = &open;
        for (metrics, expected) in [
            (None, vec!["open", "secret"]),
            (Some(only_open), vec!["open"]),
        ] {
            let found = with_filters(&[&selector], metrics, |filters| {
                let names = filters[0].hints.iter().find_map(|hint| match hint {
                    Hint::Metrics(names) => Some(names.clone()),
                    Hint::Label(..) | Hint::MetricNames(_) => None,
                });
                names.map(|names| {
                    names
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect::<Vec<_>>()
                })
            });
            assert_eq!(
                found,
                Some(expected.iter().map(|name| (*name).to_owned()).collect())
            );
        }
    }
}
