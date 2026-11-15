//! Офлайн-разбор распознанной речи по ключевым корням.
//! Нормализует строку (lowercase, ё -> е) и ищет сочетания корней.

use crate::ForecastSnapshot;
use crate::report::{ReportInput, ReportIntent, ReportOptions, build_report, push_pressure};
use crate::speech::{self, Gender, Unit};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// Ключевое слово активации голосового управления.
pub const WAKE_WORD: &str = "синоптик";

/// Экран станции.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScreenId {
    MainHybrid,
    MainOutdoor,
    MainIndoor,
    Hourly,
    Weekly,
    /// Атмосферное давление за 24 ч (прежде — единственный экран «Графики»,
    /// старое имя остаётся допустимым при десериализации конфигураций).
    #[serde(alias = "Graphs")]
    GraphPressure,
    GraphOutdoorTemp,
    GraphIndoorTemp,
    Insights,
    Slideshow,
    Settings,
}

impl ScreenId {
    /// Алиас прежнего единого экрана графиков.
    #[allow(non_upper_case_globals)]
    pub const Graphs: ScreenId = ScreenId::GraphPressure;

    pub fn nav_token(self) -> &'static str {
        match self {
            ScreenId::MainHybrid => "nav_main",
            ScreenId::MainOutdoor => "nav_main_outdoor",
            ScreenId::MainIndoor => "nav_main_indoor",
            ScreenId::Hourly => "nav_hourly",
            ScreenId::Weekly => "nav_week",
            ScreenId::GraphPressure => "nav_graph_pressure",
            ScreenId::GraphOutdoorTemp => "nav_graph_outdoor_temp",
            ScreenId::GraphIndoorTemp => "nav_graph_indoor_temp",
            ScreenId::Insights => "nav_sport_dacha",
            ScreenId::Slideshow => "nav_slideshow",
            ScreenId::Settings => "nav_settings",
        }
    }

    /// Ключ экрана в веб-интерфейсе симулятора (совпадает с ключами
    /// `SCREENS_ALL` в HTML_SIMULATOR и с id `#sc-<key>`).
    pub fn web_key(self) -> &'static str {
        match self {
            ScreenId::MainHybrid => "main",
            ScreenId::MainOutdoor => "outdoor",
            ScreenId::MainIndoor => "indoor",
            ScreenId::Hourly => "hourly",
            ScreenId::Weekly => "weekly",
            ScreenId::GraphPressure => "graphs",
            ScreenId::GraphOutdoorTemp => "graphs-outdoor",
            ScreenId::GraphIndoorTemp => "graphs-indoor",
            ScreenId::Insights => "insights",
            ScreenId::Slideshow => "slideshow",
            ScreenId::Settings => "settings",
        }
    }

    /// Читаемое название экрана для отображения.
    pub fn label(self) -> &'static str {
        match self {
            ScreenId::MainHybrid => "Главный",
            ScreenId::MainOutdoor => "Улица",
            ScreenId::MainIndoor => "Дом",
            ScreenId::Hourly => "Почасовой",
            ScreenId::Weekly => "Неделя",
            ScreenId::GraphPressure => "Давление",
            ScreenId::GraphOutdoorTemp => "Улица, 24 ч",
            ScreenId::GraphIndoorTemp => "Дом, 24 ч",
            ScreenId::Insights => "Сезон",
            ScreenId::Slideshow => "Слайд-шоу",
            ScreenId::Settings => "Настройки",
        }
    }
}

/// Распознанная голосовая команда.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceCommand {
    /// Озвучить сводку по заданному интенту.
    SpeakReport(ReportIntent),
    /// Перейти на экран.
    Navigate(ScreenId),
    /// Озвучить текущее время.
    CurrentTime,
    /// Озвучить текущую дату.
    CurrentDate,
    /// Озвучить только давление.
    PressureOnly,
    /// Озвучить только влажность.
    HumidityOnly,
    /// Озвучить только видимость.
    VisibilityOnly,
    /// Озвучить только УФ-индекс.
    UvIndexOnly,
    /// Активация по ключевому слову без последующей команды.
    AckReady,
    /// Перейти к следующему экрану.
    NextScreen,
    /// Перейти к предыдущему экрану.
    PreviousScreen,
    /// Увеличить громкость.
    VolumeUp,
    /// Уменьшить громкость.
    VolumeDown,
}

impl VoiceCommand {
    /// Собирает последовательность аудиотокенов для команды.
    pub fn response_tokens(&self, input: &ReportInput<'_>, options: &ReportOptions) -> Vec<String> {
        match self {
            Self::SpeakReport(intent) => build_report(input, options, *intent),
            Self::Navigate(screen) => vec![screen.nav_token().to_owned()],
            Self::CurrentTime => {
                let mut tokens = Vec::new();
                if let Some(time) = local_time(input.now, options.utc_offset_seconds) {
                    tokens.push("lead_time_now".to_owned());
                    crate::report::push_clock_hm(&mut tokens, time.hour(), time.minute());
                }
                tokens
            }
            Self::CurrentDate => {
                let mut tokens = Vec::new();
                tokens.push("lead_date_today".to_owned());
                let date = local_date(input.now, options.utc_offset_seconds);
                tokens.push(dow_nom_token(date.weekday()));
                tokens.push(day_ord_token(date.day()));
                tokens.push(month_gen_token(date.month()));
                tokens
            }
            Self::PressureOnly => {
                let mut tokens = Vec::new();
                if let Some(indoor) = input.indoor {
                    push_pressure(&mut tokens, "lead_press_pa", indoor.pressure_hpa, options);
                }
                tokens
            }
            Self::HumidityOnly => {
                let mut tokens = Vec::new();
                if let Some(indoor) = input.indoor {
                    tokens.push("lead_hum_in".to_owned());
                    push_integer(
                        &mut tokens,
                        indoor.relative_humidity_pct.round() as i64,
                        Gender::Masculine,
                    );
                    tokens.push(speech::unit_token_for_integer(
                        Unit::Percent,
                        indoor.relative_humidity_pct.round() as i64,
                    ));
                }
                tokens
            }
            Self::VisibilityOnly => {
                let mut tokens = Vec::new();
                let visibility = input
                    .forecast
                    .and_then(|f| current_hour(f, input.now))
                    .and_then(|h| h.visibility_m)
                    .unwrap_or(0.0);
                tokens.push("lead_visibility".to_owned());
                let tenths = crate::report::to_tenths(visibility);
                push_tenths(&mut tokens, tenths);
                tokens.push(speech::unit_token_for_tenths(Unit::Metre, tenths));
                if visibility >= 5000.0 {
                    tokens.push("vis_good".to_owned());
                } else {
                    tokens.push("vis_fog_poor".to_owned());
                }
                tokens
            }
            Self::UvIndexOnly => {
                let mut tokens = Vec::new();
                let today = local_date(input.now, options.utc_offset_seconds);
                let uv = input
                    .forecast
                    .and_then(|f| {
                        f.daily
                            .iter()
                            .find(|d| d.date == today)
                            .and_then(|d| d.uv_index_max)
                    })
                    .unwrap_or(0.0);
                tokens.push("lead_uv_index".to_owned());
                let tenths = crate::report::to_tenths(uv);
                push_tenths(&mut tokens, tenths);
                tokens.push(speech::unit_token_for_tenths(Unit::Point, tenths));
                let level = if uv <= 2.0 {
                    "uv_low"
                } else if uv <= 5.0 {
                    "uv_moderate"
                } else {
                    "uv_high"
                };
                tokens.push(level.to_owned());
                tokens
            }
            Self::AckReady => vec!["ack_ready".to_owned()],
            Self::NextScreen => vec!["nav_next".to_owned()],
            Self::PreviousScreen => vec!["nav_prev".to_owned()],
            Self::VolumeUp => vec!["cmd_vol_up".to_owned()],
            Self::VolumeDown => vec!["cmd_vol_down".to_owned()],
        }
    }
}

/// Результат разбора голосовой команды.
#[derive(Debug, PartialEq, Eq)]
pub enum ParseOutcome {
    Command(VoiceCommand),
    HeardNothing(&'static str),
    NotUnderstood,
}

/// Нормализует строку: нижний регистр, ё -> е, удаление лишних пробелов.
fn normalize(query: &str) -> String {
    query
        .to_lowercase()
        .replace('ё', "е")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Проверяет, содержит ли нормализованная строка любой из корней.
fn has_any(text: &str, roots: &[&str]) -> bool {
    roots.iter().any(|root| text.contains(*root))
}

/// Разбирает голосовую команду.
pub fn parse_voice_query(query: &str, gender: Gender) -> ParseOutcome {
    let mut text = normalize(query);
    if text.is_empty() {
        return ParseOutcome::HeardNothing(match gender {
            Gender::Masculine => "err_not_heard_m",
            Gender::Feminine => "err_not_heard_f",
        });
    }

    if text == WAKE_WORD {
        return ParseOutcome::Command(VoiceCommand::AckReady);
    }
    if let Some(rest) = text.strip_prefix(WAKE_WORD)
        && let Some(rest) = rest.strip_prefix(' ')
    {
        let rest = rest.trim_start();
        if rest.is_empty() {
            return ParseOutcome::Command(VoiceCommand::AckReady);
        }
        text = rest.to_owned();
    }

    if has_any(&text, &["следующ", "дальше", "вперед"]) {
        return ParseOutcome::Command(VoiceCommand::NextScreen);
    }
    if has_any(&text, &["предыдущ", "назад"]) {
        return ParseOutcome::Command(VoiceCommand::PreviousScreen);
    }
    if has_any(&text, &["громче", "прибавь звук", "громкость выше"]) {
        return ParseOutcome::Command(VoiceCommand::VolumeUp);
    }
    if has_any(&text, &["тише", "убавь звук", "громкость ниже"]) {
        return ParseOutcome::Command(VoiceCommand::VolumeDown);
    }

    if has_any(&text, &["слайд", "фото", "слайдшоу", "картинк"]) {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Slideshow));
    }
    if has_any(&text, &["график", "графики", "история"]) {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Graphs));
    }
    let context_words = has_any(&text, &["экран", "открой", "покажи", "верни"]);
    if has_any(&text, &["главн", "домой", "текущ"]) && context_words {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::MainHybrid));
    }
    if has_any(&text, &["экран улицы"]) || (context_words && has_any(&text, &["улиц", "на улице"]))
    {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::MainOutdoor));
    }
    if has_any(&text, &["экран дома"]) || (context_words && has_any(&text, &["дом", "в доме"]))
    {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::MainIndoor));
    }
    if has_any(&text, &["почасов", "по часам"]) {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Hourly));
    }
    if has_any(
        &text,
        &[
            "спорт",
            "лыж",
            "трасс",
            "запад",
            "домаш",
            "сезон",
            "аналитик",
            "инсайт",
            "почва",
        ],
    ) {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Insights));
    }
    if has_any(&text, &["настройк", "параметр", "меню"]) {
        return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Settings));
    }
    if has_any(&text, &["праздник"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::HolidayToday));
    }
    if has_any(&text, &["лыж", "трасс", "снег"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::SkiConditions));
    }
    if has_any(&text, &["заморозк", "минус"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WhenFrost));
    }
    if has_any(&text, &["плюс", "потеплеет"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WhenStablePlus));
    }
    if has_any(&text, &["восход", "закат", "солнц"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::AstronomySun));
    }
    if has_any(&text, &["выходн", "суббот", "воскрес"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WeekendForecast));
    }
    let show_open = has_any(&text, &["покажи", "открой"]);
    if has_any(&text, &["недел"]) {
        if show_open {
            return ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Weekly));
        }
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WeekSummary));
    }
    if has_any(&text, &["завтра"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::TomorrowForecast));
    }
    if has_any(&text, &["вечер", "дождь"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::EveningForecast));
    }
    if has_any(&text, &["давлен", "барометр"]) {
        return ParseOutcome::Command(VoiceCommand::PressureOnly);
    }
    if has_any(&text, &["влажност"]) {
        return ParseOutcome::Command(VoiceCommand::HumidityOnly);
    }
    if has_any(&text, &["видимост", "туман"]) {
        return ParseOutcome::Command(VoiceCommand::VisibilityOnly);
    }
    if has_any(&text, &["ультрафиолет", "уф"]) {
        return ParseOutcome::Command(VoiceCommand::UvIndexOnly);
    }
    if has_any(&text, &["погод", "сейчас", "улиц", "дом"]) {
        return ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::CurrentSummary));
    }
    if has_any(&text, &["сколько врем", "час"]) {
        return ParseOutcome::Command(VoiceCommand::CurrentTime);
    }
    if has_any(&text, &["какое число", "какая дата"]) {
        return ParseOutcome::Command(VoiceCommand::CurrentDate);
    }

    ParseOutcome::NotUnderstood
}

fn local_time(
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
) -> Option<DateTime<chrono::FixedOffset>> {
    let offset = chrono::FixedOffset::east_opt(utc_offset_seconds)?;
    Some(now.with_timezone(&offset))
}

fn local_date(now: DateTime<Utc>, utc_offset_seconds: i32) -> chrono::NaiveDate {
    local_time(now, utc_offset_seconds)
        .map(|time| time.date_naive())
        .unwrap_or_else(|| now.date_naive())
}

fn current_hour(forecast: &ForecastSnapshot, now: DateTime<Utc>) -> Option<&crate::HourlyForecast> {
    forecast
        .hourly
        .iter()
        .find(|hour| hour.at <= now && now < hour.at + chrono::Duration::hours(1))
}

fn dow_nom_token(weekday: chrono::Weekday) -> String {
    match weekday.number_from_monday() {
        1 => "dow_nom_1",
        2 => "dow_nom_2",
        3 => "dow_nom_3",
        4 => "dow_nom_4",
        5 => "dow_nom_5",
        6 => "dow_nom_6",
        7 => "dow_nom_7",
        _ => unreachable!(),
    }
    .to_owned()
}

fn day_ord_token(day: u32) -> String {
    format!("day_ord_{}", day.clamp(1, 31))
}

fn month_gen_token(month: u32) -> String {
    format!("month_gen_{}", month.clamp(1, 12))
}

fn push_integer(tokens: &mut Vec<String>, value: i64, gender: Gender) {
    if let Ok(parts) = speech::integer_tokens(value, gender) {
        tokens.extend(parts.into_iter().map(str::to_owned));
    }
}

fn push_tenths(tokens: &mut Vec<String>, tenths: i64) {
    if let Ok(parts) = speech::tenths_tokens(tenths, Gender::Masculine) {
        tokens.extend(parts.into_iter().map(str::to_owned));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ForecastFreshness;
    use crate::report::ReportIntent;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 5, 12, 30, 0).unwrap()
    }

    fn input() -> ReportInput<'static> {
        ReportInput {
            now: now(),
            connected: false,
            outdoor: None,
            indoor: None,
            forecast: None,
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        }
    }

    #[test]
    fn empty_query_returns_heard_nothing_by_gender() {
        let m = parse_voice_query("", Gender::Masculine);
        assert_eq!(m, ParseOutcome::HeardNothing("err_not_heard_m"));
        let f = parse_voice_query("", Gender::Feminine);
        assert_eq!(f, ParseOutcome::HeardNothing("err_not_heard_f"));
    }

    #[test]
    fn unknown_query_returns_not_understood() {
        assert_eq!(
            parse_voice_query("абракадабра хокус покус", Gender::Masculine),
            ParseOutcome::NotUnderstood
        );
    }

    #[test]
    fn navigation_keywords() {
        assert!(matches!(
            parse_voice_query("покажи слайдшоу", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Slideshow))
        ));
        assert!(matches!(
            parse_voice_query("открой графики", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Graphs))
        ));
        assert!(matches!(
            parse_voice_query("главный экран", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::MainHybrid))
        ));
        assert!(matches!(
            parse_voice_query("вернись домой на экран", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::MainHybrid))
        ));
        assert!(matches!(
            parse_voice_query("экран улицы", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::MainOutdoor))
        ));
        assert!(matches!(
            parse_voice_query("экран дома", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::MainIndoor))
        ));
        assert!(matches!(
            parse_voice_query("почасовой прогноз", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Hourly))
        ));
        assert!(matches!(
            parse_voice_query("по часам", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Hourly))
        ));
        assert!(matches!(
            parse_voice_query("спорт лыжи снег", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Insights))
        ));
        assert!(matches!(
            parse_voice_query("открой настройки", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Settings))
        ));
        assert!(matches!(
            parse_voice_query("главный без контекста", Gender::Masculine),
            ParseOutcome::NotUnderstood
        ));
    }

    #[test]
    fn report_intent_keywords() {
        assert!(matches!(
            parse_voice_query("какой праздник сегодня", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::HolidayToday))
        ));
        assert!(matches!(
            parse_voice_query("сколько времени", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::CurrentTime)
        ));
        assert!(matches!(
            parse_voice_query("какая дата", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::CurrentDate)
        ));
        assert!(matches!(
            parse_voice_query("давление", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::PressureOnly)
        ));
        assert!(matches!(
            parse_voice_query("влажность", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::HumidityOnly)
        ));
        assert!(matches!(
            parse_voice_query("видимость", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::VisibilityOnly)
        ));
        assert!(matches!(
            parse_voice_query("ультрафиолет", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::UvIndexOnly)
        ));
        assert!(matches!(
            parse_voice_query("завтра погода", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::TomorrowForecast))
        ));
        assert!(matches!(
            parse_voice_query("вечер дождь", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::EveningForecast))
        ));
        assert!(matches!(
            parse_voice_query("неделю погода", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WeekSummary))
        ));
        assert!(matches!(
            parse_voice_query("покажи неделю", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Weekly))
        ));
        assert!(matches!(
            parse_voice_query("заморозки", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WhenFrost))
        ));
        assert!(matches!(
            parse_voice_query("плюс потеплеет", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WhenStablePlus))
        ));
        assert!(matches!(
            parse_voice_query("восход солнца", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::AstronomySun))
        ));
        assert!(matches!(
            parse_voice_query("выходные", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::WeekendForecast))
        ));
        assert!(matches!(
            parse_voice_query("лыжная трасса", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Insights))
        ));
        assert!(matches!(
            parse_voice_query("погода сейчас", Gender::Masculine),
            ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::CurrentSummary))
        ));
    }

    #[test]
    fn current_date_response_tokens() {
        let cmd = VoiceCommand::CurrentDate;
        let tokens = cmd.response_tokens(&input(), &ReportOptions::default());
        assert!(tokens.contains(&"lead_date_today".to_owned()));
        assert!(tokens.iter().any(|t| t.starts_with("dow_nom_")));
        assert!(tokens.iter().any(|t| t.starts_with("day_ord_")));
        assert!(tokens.iter().any(|t| t.starts_with("month_gen_")));
    }
}
