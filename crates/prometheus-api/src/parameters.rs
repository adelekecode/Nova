use crate::{
    Failure,
    time::{read_duration, read_time},
};

/// The parameters of a request, from the address and from a form. If one is there twice, the first one counts.
pub struct Parameters<'a>(pub &'a [(String, String)]);

impl<'a> Parameters<'a> {
    pub fn get(&self, name: &str) -> Option<&'a str> {
        self.all(name).next()
    }

    pub fn all(&self, name: &str) -> impl Iterator<Item = &'a str> {
        let found = self.0.iter().filter(move |(found, _)| found == name);
        found.map(|(_, value)| value.as_str())
    }

    /// Reads a time in milliseconds.
    pub fn time(&self, name: &str) -> Result<Option<i64>, Failure> {
        // Prometheus treats an empty time like a missing one.
        let text = self.get(name).filter(|text| !text.is_empty());
        text.map(|text| read_time(text).ok_or_else(|| invalid(name, text, "a time")))
            .transpose()
    }

    /// Reads a time that can't be left out.
    pub fn required_time(&self, name: &str) -> Result<i64, Failure> {
        self.time(name)?
            .ok_or_else(|| Failure::bad_data(format!("the parameter {name} is missing")))
    }

    /// Reads a duration in milliseconds, which has to be at least one.
    pub fn duration(&self, name: &str) -> Result<Option<i64>, Failure> {
        let text = self.get(name).filter(|text| !text.is_empty());
        let duration = text.map(|text| {
            let duration = read_duration(text).ok_or_else(|| invalid(name, text, "a duration"))?;
            if duration < 1 {
                return Err(Failure::bad_data(format!(
                    "the parameter {name} has to be at least one millisecond"
                )));
            }
            Ok(duration)
        });
        duration.transpose()
    }

    /// Returns how many results are wanted at most, if there is a limit.
    pub fn limit(&self) -> Result<Option<usize>, Failure> {
        let text = self.get("limit").filter(|text| !text.is_empty());
        let limit = text.map(|text| {
            let limit: Result<u64, _> = text.parse();
            limit.map_err(|_| invalid("limit", text, "a number of results"))
        });
        let limit = limit.transpose()?.filter(|limit| *limit > 0);
        Ok(limit.map(|limit| usize::try_from(limit).unwrap_or(usize::MAX)))
    }
}

fn invalid(name: &str, text: &str, expected: &str) -> Failure {
    let shown: String = text.chars().take(64).collect();
    Failure::bad_data(format!("the parameter {name} isn't {expected}: {shown:?}"))
}
