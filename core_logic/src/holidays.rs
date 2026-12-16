use super::holiday_data::{FIXED, FLOATING, TITLES};
use crate::HolidayEvent;
use crate::prelude::*;
use chrono::{Datelike, NaiveDate};

fn collect_indices(data: &str, key: &str, out: &mut Vec<usize>) {
    for entry in data.split(';') {
        let Some((day_key, indices)) = entry.split_once('=') else {
            continue;
        };
        if day_key != key {
            continue;
        }
        for raw in indices.split(',') {
            if let Ok(index) = raw.parse::<usize>()
                && index < TITLES.len()
                && !out.contains(&index)
            {
                out.push(index);
            }
        }
    }
}

fn indices_on(date: NaiveDate) -> Vec<usize> {
    let key = format!("{:02}-{:02}", date.month(), date.day());
    let mut indices = Vec::new();
    collect_indices(FIXED, &key, &mut indices);
    let year = format!("{}", date.year());
    if let Some((_, floating)) = FLOATING.iter().find(|(value, _)| *value == year) {
        collect_indices(floating, &key, &mut indices);
    }
    indices
}

pub fn holidays_on(date: NaiveDate) -> Vec<HolidayEvent> {
    indices_on(date)
        .into_iter()
        .filter_map(|index| TITLES.get(index).copied())
        .map(|(title, token)| HolidayEvent {
            title: title.to_owned(),
            token: token.to_owned(),
        })
        .collect()
}

pub fn holiday_titles_on(date: NaiveDate) -> Vec<&'static str> {
    indices_on(date)
        .into_iter()
        .filter_map(|index| TITLES.get(index).map(|(title, _)| *title))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn fixed_and_floating_holidays_are_available() {
        let titles = holiday_titles_on(date(2026, 1, 1));
        assert_eq!(titles, ["Новогодние каникулы", "Новый Год"]);
        assert!(holiday_titles_on(date(2026, 4, 12)).contains(&"Пасха"));
        assert!(holiday_titles_on(date(2027, 5, 9)).contains(&"День Победы"));
    }

    #[test]
    fn holiday_events_keep_tokens_for_speech() {
        let events = holidays_on(date(2026, 5, 9));
        assert!(events.iter().any(|event| event.title == "День Победы"));
        assert!(events.iter().all(|event| !event.token.is_empty()));
    }

    #[test]
    fn empty_day_has_no_holidays() {
        assert!(holiday_titles_on(date(2026, 3, 10)).is_empty());
    }
}
