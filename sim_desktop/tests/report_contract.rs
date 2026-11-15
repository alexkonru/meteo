use chrono::{Duration, TimeZone, Utc};
use core_logic::report::{ReportInput, ReportIntent, ReportOptions, build_report};
use core_logic::speech::Gender;
use core_logic::voice_cmd::{ParseOutcome, ScreenId, VoiceCommand, parse_voice_query};
use core_logic::{
    DailyForecast, ForecastFreshness, ForecastSnapshot, HolidayCalendar, HourlyForecast,
    IndoorReading, OutdoorReading,
};
use std::fs;
use std::path::{Path, PathBuf};

fn audio_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../audio/sdcard_voices")
}

fn token_has_audio(token: &str) -> bool {
    let directory = audio_root().join("voice_1_eugene");
    directory.join(format!("{token}.wav")).exists()
        || (0..32).any(|index| directory.join(format!("{token}_{index}.wav")).exists())
}

fn calendar() -> HolidayCalendar {
    let path = audio_root().join("holidays_calendar.json");
    let bytes = fs::read(path).expect("holiday calendar must exist");
    let calendar: HolidayCalendar = serde_json::from_slice(&bytes).expect("valid calendar JSON");
    calendar.validate().expect("calendar must validate");
    calendar
}

#[test]
fn report_tokens_resolve_to_existing_wav_files() {
    let calendar = calendar();
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 9, 30, 0).unwrap();
    let holidays: Vec<_> = calendar
        .events_on_date(now.date_naive())
        .into_iter()
        .cloned()
        .collect();
    assert!(!holidays.is_empty(), "New Year must be in the calendar");

    let outdoor = OutdoorReading {
        temperature_c: -12.4,
        sampled_at: now,
    };
    let indoor = IndoorReading {
        temperature_c: 20.6,
        relative_humidity_pct: 43.0,
        pressure_hpa: 1012.8,
        sampled_at: now,
    };
    let input = ReportInput {
        now,
        connected: false,
        outdoor: Some(&outdoor),
        indoor: Some(&indoor),
        forecast: None,
        freshness: ForecastFreshness::Missing,
        holidays: &holidays,
        baro_trend: None,
    };
    let tokens = build_report(
        &input,
        &ReportOptions::default(),
        ReportIntent::CurrentSummary,
    );

    let missing: Vec<_> = tokens
        .iter()
        .filter(|token| !token_has_audio(token))
        .collect();
    assert!(missing.is_empty(), "missing audio for tokens: {missing:?}");
}

#[test]
fn detailed_indoor_tokens_resolve_to_existing_wav_files() {
    let now = Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap();
    let outdoor = OutdoorReading {
        temperature_c: -5.0,
        sampled_at: now,
    };
    let indoor = IndoorReading {
        temperature_c: 21.0,
        relative_humidity_pct: 45.0,
        pressure_hpa: 1013.2,
        sampled_at: now,
    };
    let input = ReportInput {
        now,
        connected: false,
        outdoor: Some(&outdoor),
        indoor: Some(&indoor),
        forecast: None,
        freshness: ForecastFreshness::Missing,
        holidays: &[],
        baro_trend: None,
    };
    let tokens = build_report(
        &input,
        &ReportOptions {
            detailed: true,
            ..ReportOptions::default()
        },
        ReportIntent::CurrentSummary,
    );

    assert!(tokens.contains(&"lead_temp_in_feels".to_owned()));
    assert!(tokens.iter().any(|t| t.starts_with("indoor_air_")));
    assert!(tokens.contains(&"lead_dew_point".to_owned()));
    assert!(!tokens.contains(&"lead_temp_feels".to_owned()));

    let missing: Vec<_> = tokens
        .iter()
        .filter(|token| !token_has_audio(token))
        .collect();
    assert!(missing.is_empty(), "missing audio for tokens: {missing:?}");
}

#[test]
fn detailed_indoor_humidity_rating_thresholds() {
    let now = Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap();
    for (humidity, expected) in [
        (20.0, "indoor_air_dry"),
        (45.0, "indoor_air_comfort"),
        (75.0, "indoor_air_humid"),
    ] {
        let indoor = IndoorReading {
            temperature_c: 21.0,
            relative_humidity_pct: humidity,
            pressure_hpa: 1013.2,
            sampled_at: now,
        };
        let input = ReportInput {
            now,
            connected: false,
            outdoor: None,
            indoor: Some(&indoor),
            forecast: None,
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        };
        let tokens = build_report(
            &input,
            &ReportOptions {
                detailed: true,
                ..ReportOptions::default()
            },
            ReportIntent::CurrentSummary,
        );
        assert!(tokens.contains(&expected.to_owned()), "humidity {humidity}");
    }
}

#[test]
fn calendar_covers_every_year_from_2026_through_2099() {
    let calendar = calendar();
    for year in 2026..=2099 {
        assert!(
            calendar.floating_by_year.contains_key(&year.to_string()),
            "floating holidays are missing for {year}"
        );
    }
    assert!(!calendar.floating_by_year.contains_key("2100"));
}

#[test]
fn every_holiday_token_has_audio() {
    let calendar = calendar();
    let mut tokens = std::collections::BTreeSet::new();
    for events in calendar.fixed.values() {
        tokens.extend(events.iter().map(|event| &event.token));
    }
    for days in calendar.floating_by_year.values() {
        for events in days.values() {
            tokens.extend(events.iter().map(|event| &event.token));
        }
    }
    let missing: Vec<_> = tokens
        .into_iter()
        .filter(|token| !token_has_audio(token))
        .collect();
    assert!(missing.is_empty(), "missing holiday audio: {missing:?}");
}

#[test]
fn all_nav_tokens_have_audio() {
    for screen in [
        ScreenId::MainHybrid,
        ScreenId::MainOutdoor,
        ScreenId::MainIndoor,
        ScreenId::Hourly,
        ScreenId::Weekly,
        ScreenId::GraphPressure,
        ScreenId::GraphOutdoorTemp,
        ScreenId::GraphIndoorTemp,
        ScreenId::Insights,
        ScreenId::Slideshow,
        ScreenId::Settings,
    ] {
        assert!(
            token_has_audio(screen.nav_token()),
            "missing audio for nav token {}",
            screen.nav_token()
        );
    }
}

fn test_input() -> ReportInput<'static> {
    let now = Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap();
    let outdoor = Box::leak(Box::new(OutdoorReading {
        temperature_c: -5.0,
        sampled_at: now,
    }));
    let indoor = Box::leak(Box::new(IndoorReading {
        temperature_c: 21.0,
        relative_humidity_pct: 45.0,
        pressure_hpa: 1013.2,
        sampled_at: now,
    }));
    ReportInput {
        now,
        connected: false,
        outdoor: Some(outdoor),
        indoor: Some(indoor),
        forecast: Some(test_forecast()),
        freshness: ForecastFreshness::Missing,
        holidays: &[],
        baro_trend: None,
    }
}

fn test_forecast() -> &'static ForecastSnapshot {
    use chrono::NaiveDate;
    static FORECAST: std::sync::OnceLock<ForecastSnapshot> = std::sync::OnceLock::new();
    FORECAST.get_or_init(|| {
        let now = Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap();
        ForecastSnapshot {
            schema_version: 1,
            fetched_at: now,
            valid_from: now,
            valid_until: now + Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![HourlyForecast {
                at: now,
                temperature_c: Some(-3.0),
                relative_humidity_pct: Some(80.0),
                apparent_temperature_c: None,
                precipitation_mm: Some(0.0),
                precipitation_probability_pct: Some(40.0),
                snowfall_cm: Some(0.0),
                weather_code: Some(0),
                wind_speed_kmh: Some(18.0),
                wind_gusts_kmh: Some(36.0),
                pressure_msl_hpa: Some(1013.0),
                soil_temperature_0cm_c: None,
                soil_moisture_0_1cm: None,
                snow_depth_cm: Some(12.0),
                visibility_m: Some(8000.0),
                uv_index: Some(3.0),
            }],
            daily: vec![
                DailyForecast {
                    date: NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
                    weather_code: Some(0),
                    temperature_min_c: Some(-6.0),
                    temperature_max_c: Some(-1.0),
                    precipitation_sum_mm: Some(0.0),
                    precipitation_probability_max_pct: Some(10.0),
                    snowfall_sum_cm: Some(0.0),
                    sunrise: Some(Utc.with_ymd_and_hms(2026, 11, 5, 3, 30, 0).unwrap()),
                    sunset: Some(Utc.with_ymd_and_hms(2026, 11, 5, 12, 10, 0).unwrap()),
                    uv_index_max: Some(3.0),
                },
                DailyForecast {
                    date: NaiveDate::from_ymd_opt(2026, 11, 6).unwrap(),
                    weather_code: Some(0),
                    temperature_min_c: Some(-7.0),
                    temperature_max_c: Some(-2.0),
                    precipitation_sum_mm: Some(1.2),
                    precipitation_probability_max_pct: Some(30.0),
                    snowfall_sum_cm: Some(3.0),
                    sunrise: None,
                    sunset: None,
                    uv_index_max: Some(2.0),
                },
            ],
        }
    })
}

#[test]
fn all_voice_command_tokens_have_audio() {
    let input = test_input();
    let options = ReportOptions::default();

    let commands = [
        VoiceCommand::SpeakReport(ReportIntent::CurrentSummary),
        VoiceCommand::SpeakReport(ReportIntent::EveningForecast),
        VoiceCommand::SpeakReport(ReportIntent::TomorrowForecast),
        VoiceCommand::SpeakReport(ReportIntent::WeekendForecast),
        VoiceCommand::SpeakReport(ReportIntent::WeekSummary),
        VoiceCommand::SpeakReport(ReportIntent::WhenFrost),
        VoiceCommand::SpeakReport(ReportIntent::WhenStablePlus),
        VoiceCommand::SpeakReport(ReportIntent::SkiConditions),
        VoiceCommand::SpeakReport(ReportIntent::AstronomySun),
        VoiceCommand::SpeakReport(ReportIntent::HolidayToday),
        VoiceCommand::Navigate(ScreenId::MainHybrid),
        VoiceCommand::Navigate(ScreenId::Slideshow),
        VoiceCommand::Navigate(ScreenId::Graphs),
        VoiceCommand::CurrentTime,
        VoiceCommand::CurrentDate,
        VoiceCommand::PressureOnly,
        VoiceCommand::HumidityOnly,
        VoiceCommand::VisibilityOnly,
        VoiceCommand::UvIndexOnly,
        VoiceCommand::AckReady,
        VoiceCommand::NextScreen,
        VoiceCommand::PreviousScreen,
        VoiceCommand::VolumeUp,
        VoiceCommand::VolumeDown,
    ];

    for cmd in commands {
        let tokens = cmd.response_tokens(&input, &options);
        let missing: Vec<_> = tokens.iter().filter(|t| !token_has_audio(t)).collect();
        assert!(
            missing.is_empty(),
            "command {:?} missing audio for tokens: {missing:?}",
            cmd
        );
    }
}

#[test]
fn parse_voice_query_key_phrases() {
    assert!(matches!(
        parse_voice_query("покажи слайдшоу", Gender::Masculine),
        ParseOutcome::Command(VoiceCommand::Navigate(ScreenId::Slideshow))
    ));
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
        parse_voice_query("абракадабра", Gender::Masculine),
        ParseOutcome::NotUnderstood
    ));
    assert_eq!(
        parse_voice_query("", Gender::Masculine),
        ParseOutcome::HeardNothing("err_not_heard_m")
    );
    assert_eq!(
        parse_voice_query("", Gender::Feminine),
        ParseOutcome::HeardNothing("err_not_heard_f")
    );

    assert!(matches!(
        parse_voice_query("синоптик", Gender::Masculine),
        ParseOutcome::Command(VoiceCommand::AckReady)
    ));
    assert!(matches!(
        parse_voice_query("синоптик какая погода на улице", Gender::Masculine),
        ParseOutcome::Command(VoiceCommand::SpeakReport(ReportIntent::CurrentSummary))
    ));
    assert!(matches!(
        parse_voice_query("следующий экран", Gender::Masculine),
        ParseOutcome::Command(VoiceCommand::NextScreen)
    ));
    assert!(matches!(
        parse_voice_query("предыдущий экран", Gender::Masculine),
        ParseOutcome::Command(VoiceCommand::PreviousScreen)
    ));
    assert!(matches!(
        parse_voice_query("громче", Gender::Masculine),
        ParseOutcome::Command(VoiceCommand::VolumeUp)
    ));
    assert!(matches!(
        parse_voice_query("тише", Gender::Masculine),
        ParseOutcome::Command(VoiceCommand::VolumeDown)
    ));
}
