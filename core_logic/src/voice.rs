//! Deterministic voice-pack summary planning.
//!
//! The firmware never synthesises speech. This module maps weather readings and
//! a local date to the fixed clip IDs stored in `voice_pack.bin`.

use crate::config::WindSpeedUnit;
#[cfg(not(feature = "std"))]
use crate::math::FloatMath;
use crate::prelude::*;
use crate::report::PressureUnit;
use crate::speech::{self, Gender};
use chrono::{Datelike, Duration, NaiveDate};

pub const CLIP_COUNT: usize = 139;
const PHRASE_PAUSE_MS: u16 = 220;

macro_rules! define_clips {
    ($($name:ident),+ $(,)?) => {
        /// Clip IDs stored in the `voice_pack.bin` index.
        #[repr(u16)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum ClipId {
            $($name),+
        }

        impl ClipId {
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$name => stringify!($name)),+
                }
            }
        }

        pub const ALL_CLIPS: [ClipId; CLIP_COUNT] = [$(ClipId::$name),+];
    };
}

define_clips! {
    LeadOutdoor,
    LeadFeels,
    LeadWind,
    WindCalm,
    LeadIndoor,
    LeadHumidity,
    LeadPressure,
    LeadHoliday,
    WeatherClear,
    WeatherMostlyClear,
    WeatherPartlyCloudy,
    WeatherOvercast,
    WeatherFog,
    WeatherDrizzle,
    WeatherRain,
    WeatherFreezingRain,
    WeatherSnow,
    WeatherSnowGrains,
    WeatherRainShowers,
    WeatherSnowShowers,
    WeatherThunderstorm,
    ClimateDry,
    ClimateComfort,
    ClimateHumid,
    TrendRising,
    TrendFalling,
    TrendSteady,
    SignPlus,
    SignMinus,
    Num0,
    Num1M,
    Num1F,
    Num2M,
    Num2F,
    Num3,
    Num4,
    Num5,
    Num6,
    Num7,
    Num8,
    Num9,
    Num10,
    Num11,
    Num12,
    Num13,
    Num14,
    Num15,
    Num16,
    Num17,
    Num18,
    Num19,
    Num20,
    Num30,
    Num40,
    Num50,
    Num60,
    Num70,
    Num80,
    Num90,
    Num100,
    Num200,
    Num300,
    Num400,
    Num500,
    Num600,
    Num700,
    Num800,
    Num900,
    Thou1,
    Thou2_4,
    Thou5_0,
    FracWhole1,
    FracWholeMany,
    FracTenth1,
    FracTenthMany,
    UnitDeg1,
    UnitDeg2_4,
    UnitDeg5_0,
    UnitPct1,
    UnitPct2_4,
    UnitPct5_0,
    UnitMs1,
    UnitMs2_4,
    UnitMs5_0,
    UnitKmh1,
    UnitKmh2_4,
    UnitKmh5_0,
    UnitPa1,
    UnitPa2_4,
    UnitPa5_0,
    UnitHpa1,
    UnitHpa2_4,
    UnitHpa5_0,
    UnitKpa1,
    UnitKpa2_4,
    UnitKpa5_0,
    UnitMmhg1,
    UnitMmhg2_4,
    UnitMmhg5_0,
    HolNewYear,
    HolChristmas,
    HolOldNewYear,
    HolEpiphany,
    HolStudentsDay,
    HolWinterSports,
    HolDefenderDay,
    HolWomensDay,
    HolCosmonautics,
    HolLabourDay,
    HolRadioDay,
    HolVictoryDay,
    HolRussiaDay,
    HolRemembranceDay,
    HolIvanKupala,
    HolFamilyDay,
    HolDachaDay,
    HolAirborneDay,
    HolFlagDay,
    HolKnowledgeDay,
    HolElderlyDay,
    HolTeachersDay,
    HolUnityDay,
    HolMissileForces,
    HolPermKraiDay,
    HolConstitutionDay,
    HolPowerEngineerDay,
    HolWorldSnowDay,
    HolMaslenitsa,
    HolForgivenessSunday,
    HolPalmSunday,
    HolEaster,
    HolRadonitsa,
    HolTrinity,
    HolNavyDay,
    HolSportsDay,
    HolBuildersDay,
    HolProgrammersDay,
    HolFathersDay,
    HolMothersDay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeechItem {
    Clip(ClipId),
    PauseMs(u16),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatherSpeechInput {
    pub outdoor_c: Option<f32>,
    pub outdoor_feels_c: Option<f32>,
    pub weather_code: Option<u8>,
    pub wind_ms: Option<f32>,
    pub indoor_c: Option<f32>,
    pub indoor_humidity_pct: Option<f32>,
    pub pressure_hpa: Option<f32>,
    pub pressure_trend: i8,
    pub local_date: Option<(i32, u8, u8)>,
    pub detailed_temp: bool,
    pub wind_unit: WindSpeedUnit,
    pub pressure_unit: PressureUnit,
}

pub fn build_weather_summary(input: &WeatherSpeechInput) -> Vec<SpeechItem> {
    let mut items = Vec::new();

    if let Some(value) = input.outdoor_c.filter(|value| value.is_finite()) {
        push_clip(&mut items, ClipId::LeadOutdoor);
        push_temperature(&mut items, value, input.detailed_temp);
    }

    if let Some(code) = input.weather_code {
        push_gap(&mut items, PHRASE_PAUSE_MS);
        push_clip(&mut items, weather_clip(code));
    }

    if let Some(value) = input.outdoor_feels_c.filter(|value| value.is_finite()) {
        push_gap(&mut items, PHRASE_PAUSE_MS);
        push_clip(&mut items, ClipId::LeadFeels);
        push_temperature(&mut items, value, input.detailed_temp);
    }

    if let Some(wind_ms) = input.wind_ms.filter(|value| value.is_finite()) {
        push_gap(&mut items, PHRASE_PAUSE_MS);
        if wind_ms < 0.8 {
            push_clip(&mut items, ClipId::WindCalm);
        } else {
            push_clip(&mut items, ClipId::LeadWind);
            push_wind(&mut items, wind_ms, input.wind_unit);
        }
    }

    if let Some(value) = input.indoor_c.filter(|value| value.is_finite()) {
        push_gap(&mut items, PHRASE_PAUSE_MS);
        push_clip(&mut items, ClipId::LeadIndoor);
        push_temperature(&mut items, value, input.detailed_temp);
    }

    if let Some(value) = input.indoor_humidity_pct.filter(|value| value.is_finite()) {
        push_gap(&mut items, PHRASE_PAUSE_MS);
        push_clip(&mut items, ClipId::LeadHumidity);
        let rounded = value.round() as i64;
        push_integer(&mut items, rounded, Gender::Masculine);
        push_unit(&mut items, "unit_pct", rounded);
    }

    if let Some(value) = input.pressure_hpa.filter(|value| value.is_finite()) {
        push_gap(&mut items, PHRASE_PAUSE_MS);
        push_clip(&mut items, ClipId::LeadPressure);
        push_pressure(&mut items, value, input.pressure_unit);
    }

    if let Some(holiday) = input
        .local_date
        .and_then(date_from_tuple)
        .and_then(holiday_for_date)
    {
        push_gap(&mut items, 300);
        push_clip(&mut items, ClipId::LeadHoliday);
        push_clip(&mut items, holiday);
    }

    items
}

fn push_gap(items: &mut Vec<SpeechItem>, ms: u16) {
    if !items.is_empty() && !matches!(items.last(), Some(SpeechItem::PauseMs(_))) {
        push_pause(items, ms);
    }
}

fn push_clip(items: &mut Vec<SpeechItem>, clip: ClipId) {
    items.push(SpeechItem::Clip(clip));
}

fn push_pause(items: &mut Vec<SpeechItem>, ms: u16) {
    items.push(SpeechItem::PauseMs(ms));
}

fn push_temperature(items: &mut Vec<SpeechItem>, celsius: f32, detailed: bool) {
    let value = if detailed {
        (celsius * 10.0).round() as i64
    } else {
        celsius.round() as i64
    };
    if value > 0 {
        push_clip(items, ClipId::SignPlus);
    }
    if detailed {
        push_tenths(items, value, Gender::Masculine);
        push_tenths_unit(items, "unit_deg", value);
    } else {
        push_integer(items, value, Gender::Masculine);
        push_unit(items, "unit_deg", value);
    }
}

fn push_wind(items: &mut Vec<SpeechItem>, wind_ms: f32, unit: WindSpeedUnit) {
    let (tenths, base) = match unit {
        WindSpeedUnit::MetresPerSecond => ((wind_ms * 10.0).round() as i64, "unit_ms"),
        WindSpeedUnit::KilometresPerHour => ((wind_ms * 36.0).round() as i64, "unit_kmh"),
    };
    push_tenths(items, tenths, Gender::Masculine);
    push_tenths_unit(items, base, tenths);
}

fn push_pressure(items: &mut Vec<SpeechItem>, pressure_hpa: f32, unit: PressureUnit) {
    match unit {
        PressureUnit::Pascal => {
            let value = (pressure_hpa * 100.0).round() as i64;
            push_integer(items, value, Gender::Masculine);
            push_unit(items, "unit_pa", value);
        }
        PressureUnit::Hectopascal => {
            let value = pressure_hpa.round() as i64;
            push_integer(items, value, Gender::Masculine);
            push_unit(items, "unit_hpa", value);
        }
        PressureUnit::Kilopascal => {
            let tenths = pressure_hpa.round() as i64;
            push_tenths(items, tenths, Gender::Masculine);
            push_tenths_unit(items, "unit_kpa", tenths);
        }
        PressureUnit::MillimetreOfMercury => {
            let value = (pressure_hpa * 0.750_061_6).round() as i64;
            push_integer(items, value, Gender::Masculine);
            push_unit(items, "unit_mmhg", value);
        }
    }
}

fn push_integer(items: &mut Vec<SpeechItem>, value: i64, gender: Gender) {
    if let Ok(tokens) = speech::integer_tokens(value, gender) {
        push_tokens(items, &tokens);
    }
}

fn push_tenths(items: &mut Vec<SpeechItem>, tenths: i64, gender: Gender) {
    if let Ok(tokens) = speech::tenths_tokens(tenths, gender) {
        push_tokens(items, &tokens);
    }
}

fn push_tokens(items: &mut Vec<SpeechItem>, tokens: &[&str]) {
    for token in tokens {
        push_clip(items, token_clip(token));
    }
}

fn push_unit(items: &mut Vec<SpeechItem>, base: &str, value: i64) {
    let suffix = match speech::plural_category(value) {
        speech::PluralCategory::One => "1",
        speech::PluralCategory::Few => "2_4",
        speech::PluralCategory::Many => "5_0",
    };
    push_unit_suffix(items, base, suffix);
}

fn push_tenths_unit(items: &mut Vec<SpeechItem>, base: &str, tenths: i64) {
    let suffix = if tenths % 10 == 0 {
        match speech::plural_category(tenths / 10) {
            speech::PluralCategory::One => "1",
            speech::PluralCategory::Few => "2_4",
            speech::PluralCategory::Many => "5_0",
        }
    } else {
        "2_4"
    };
    push_unit_suffix(items, base, suffix);
}

fn push_unit_suffix(items: &mut Vec<SpeechItem>, base: &str, suffix: &str) {
    let mut token = String::from(base);
    token.push('_');
    token.push_str(suffix);
    push_clip(items, token_clip(&token));
}

fn date_from_tuple((year, month, day): (i32, u8, u8)) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(year, month as u32, day as u32)
}

fn weather_clip(code: u8) -> ClipId {
    match code {
        0 => ClipId::WeatherClear,
        1 => ClipId::WeatherMostlyClear,
        2 => ClipId::WeatherPartlyCloudy,
        3 => ClipId::WeatherOvercast,
        45 | 48 => ClipId::WeatherFog,
        51..=57 => ClipId::WeatherDrizzle,
        61..=65 => ClipId::WeatherRain,
        66 | 67 => ClipId::WeatherFreezingRain,
        71..=75 | 77 => ClipId::WeatherSnow,
        76 => ClipId::WeatherSnowGrains,
        80..=82 => ClipId::WeatherRainShowers,
        85 | 86 => ClipId::WeatherSnowShowers,
        95..=99 => ClipId::WeatherThunderstorm,
        _ => ClipId::WeatherOvercast,
    }
}

fn token_clip(token: &str) -> ClipId {
    match token {
        "sign_plus" => ClipId::SignPlus,
        "sign_minus" => ClipId::SignMinus,
        "num_0" => ClipId::Num0,
        "num_1_m" => ClipId::Num1M,
        "num_1_f" => ClipId::Num1F,
        "num_2_m" => ClipId::Num2M,
        "num_2_f" => ClipId::Num2F,
        "num_3" => ClipId::Num3,
        "num_4" => ClipId::Num4,
        "num_5" => ClipId::Num5,
        "num_6" => ClipId::Num6,
        "num_7" => ClipId::Num7,
        "num_8" => ClipId::Num8,
        "num_9" => ClipId::Num9,
        "num_10" => ClipId::Num10,
        "num_11" => ClipId::Num11,
        "num_12" => ClipId::Num12,
        "num_13" => ClipId::Num13,
        "num_14" => ClipId::Num14,
        "num_15" => ClipId::Num15,
        "num_16" => ClipId::Num16,
        "num_17" => ClipId::Num17,
        "num_18" => ClipId::Num18,
        "num_19" => ClipId::Num19,
        "num_20" => ClipId::Num20,
        "num_30" => ClipId::Num30,
        "num_40" => ClipId::Num40,
        "num_50" => ClipId::Num50,
        "num_60" => ClipId::Num60,
        "num_70" => ClipId::Num70,
        "num_80" => ClipId::Num80,
        "num_90" => ClipId::Num90,
        "num_100" => ClipId::Num100,
        "num_200" => ClipId::Num200,
        "num_300" => ClipId::Num300,
        "num_400" => ClipId::Num400,
        "num_500" => ClipId::Num500,
        "num_600" => ClipId::Num600,
        "num_700" => ClipId::Num700,
        "num_800" => ClipId::Num800,
        "num_900" => ClipId::Num900,
        "thou_1" => ClipId::Thou1,
        "thou_2_4" => ClipId::Thou2_4,
        "thou_5_0" => ClipId::Thou5_0,
        "frac_whole_1" => ClipId::FracWhole1,
        "frac_whole_many" => ClipId::FracWholeMany,
        "frac_tenth_1" => ClipId::FracTenth1,
        "frac_tenth_many" => ClipId::FracTenthMany,
        "unit_deg_1" => ClipId::UnitDeg1,
        "unit_deg_2_4" => ClipId::UnitDeg2_4,
        "unit_deg_5_0" => ClipId::UnitDeg5_0,
        "unit_pct_1" => ClipId::UnitPct1,
        "unit_pct_2_4" => ClipId::UnitPct2_4,
        "unit_pct_5_0" => ClipId::UnitPct5_0,
        "unit_ms_1" => ClipId::UnitMs1,
        "unit_ms_2_4" => ClipId::UnitMs2_4,
        "unit_ms_5_0" => ClipId::UnitMs5_0,
        "unit_kmh_1" => ClipId::UnitKmh1,
        "unit_kmh_2_4" => ClipId::UnitKmh2_4,
        "unit_kmh_5_0" => ClipId::UnitKmh5_0,
        "unit_pa_1" => ClipId::UnitPa1,
        "unit_pa_2_4" => ClipId::UnitPa2_4,
        "unit_pa_5_0" => ClipId::UnitPa5_0,
        "unit_hpa_1" => ClipId::UnitHpa1,
        "unit_hpa_2_4" => ClipId::UnitHpa2_4,
        "unit_hpa_5_0" => ClipId::UnitHpa5_0,
        "unit_kpa_1" => ClipId::UnitKpa1,
        "unit_kpa_2_4" => ClipId::UnitKpa2_4,
        "unit_kpa_5_0" => ClipId::UnitKpa5_0,
        "unit_mmhg_1" => ClipId::UnitMmhg1,
        "unit_mmhg_2_4" => ClipId::UnitMmhg2_4,
        "unit_mmhg_5_0" => ClipId::UnitMmhg5_0,
        _ => unreachable!("unknown speech token mapped to voice clip: {token}"),
    }
}

/// Returns the holiday clip for a local calendar date, if one is configured.
///
/// Moving dates are checked before fixed dates so Easter wins on 12 April.
pub fn holiday_for_date(date: NaiveDate) -> Option<ClipId> {
    if let Some(clip) = moving_holiday(date) {
        return Some(clip);
    }
    fixed_holiday(date.month(), date.day())
}

fn fixed_holiday(month: u32, day: u32) -> Option<ClipId> {
    Some(match (month, day) {
        (1, 1) => ClipId::HolNewYear,
        (1, 7) => ClipId::HolChristmas,
        (1, 14) => ClipId::HolOldNewYear,
        (1, 19) => ClipId::HolEpiphany,
        (1, 25) => ClipId::HolStudentsDay,
        (2, 7) => ClipId::HolWinterSports,
        (2, 23) => ClipId::HolDefenderDay,
        (3, 8) => ClipId::HolWomensDay,
        (4, 12) => ClipId::HolCosmonautics,
        (5, 1) => ClipId::HolLabourDay,
        (5, 7) => ClipId::HolRadioDay,
        (5, 9) => ClipId::HolVictoryDay,
        (6, 12) => ClipId::HolRussiaDay,
        (6, 22) => ClipId::HolRemembranceDay,
        (7, 7) => ClipId::HolIvanKupala,
        (7, 8) => ClipId::HolFamilyDay,
        (7, 23) => ClipId::HolDachaDay,
        (8, 2) => ClipId::HolAirborneDay,
        (8, 22) => ClipId::HolFlagDay,
        (9, 1) => ClipId::HolKnowledgeDay,
        (10, 1) => ClipId::HolElderlyDay,
        (10, 5) => ClipId::HolTeachersDay,
        (11, 4) => ClipId::HolUnityDay,
        (11, 19) => ClipId::HolMissileForces,
        (12, 1) => ClipId::HolPermKraiDay,
        (12, 12) => ClipId::HolConstitutionDay,
        (12, 22) => ClipId::HolPowerEngineerDay,
        _ => return None,
    })
}

fn moving_holiday(date: NaiveDate) -> Option<ClipId> {
    let year = date.year();
    let easter = orthodox_easter(year)?;

    if date == nth_weekday(year, 1, 6, 3)? {
        return Some(ClipId::HolWorldSnowDay);
    }
    if date == nth_weekday(year, 7, 6, -1)? {
        return Some(ClipId::HolNavyDay);
    }
    if date == nth_weekday(year, 8, 5, 2)? {
        return Some(ClipId::HolSportsDay);
    }
    if date == nth_weekday(year, 8, 6, 2)? {
        return Some(ClipId::HolBuildersDay);
    }
    if date == nth_weekday(year, 10, 6, 3)? {
        return Some(ClipId::HolFathersDay);
    }
    if date == nth_weekday(year, 11, 6, -1)? {
        return Some(ClipId::HolMothersDay);
    }
    if date.ordinal() == 256 {
        return Some(ClipId::HolProgrammersDay);
    }

    if date == easter {
        return Some(ClipId::HolEaster);
    }
    if date == easter.checked_sub_signed(Duration::days(49))? {
        return Some(ClipId::HolForgivenessSunday);
    }
    if date == easter.checked_sub_signed(Duration::days(7))? {
        return Some(ClipId::HolPalmSunday);
    }
    if date == easter.checked_add_signed(Duration::days(9))? {
        return Some(ClipId::HolRadonitsa);
    }
    if date == easter.checked_add_signed(Duration::days(49))? {
        return Some(ClipId::HolTrinity);
    }

    let days_before = easter.signed_duration_since(date).num_days();
    if (50..=55).contains(&days_before) && date.weekday().num_days_from_monday() <= 5 {
        return Some(ClipId::HolMaslenitsa);
    }

    None
}

fn orthodox_easter(year: i32) -> Option<NaiveDate> {
    let a = year.rem_euclid(4);
    let b = year.rem_euclid(7);
    let c = year.rem_euclid(19);
    let d = (19 * c + 15).rem_euclid(30);
    let e = (2 * a + 4 * b - d + 34).rem_euclid(7);
    let month = (d + e + 114) / 31;
    let day = (d + e + 114).rem_euclid(31) + 1;
    NaiveDate::from_ymd_opt(year, month as u32, day as u32)?.checked_add_signed(Duration::days(13))
}

fn nth_weekday(year: i32, month: u32, weekday: u32, nth: i32) -> Option<NaiveDate> {
    if nth > 0 {
        let first = NaiveDate::from_ymd_opt(year, month, 1)?;
        let offset = (weekday + 7 - first.weekday().num_days_from_monday()) % 7;
        first.checked_add_signed(Duration::days(offset as i64 + (nth as i64 - 1) * 7))
    } else {
        let next_month = if month == 12 {
            NaiveDate::from_ymd_opt(year + 1, 1, 1)?
        } else {
            NaiveDate::from_ymd_opt(year, month + 1, 1)?
        };
        let last = next_month.checked_sub_signed(Duration::days(1))?;
        let offset = (last.weekday().num_days_from_monday() + 7 - weekday) % 7;
        last.checked_sub_signed(Duration::days(offset as i64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clips(items: &[SpeechItem]) -> Vec<ClipId> {
        items
            .iter()
            .filter_map(|item| match item {
                SpeechItem::Clip(clip) => Some(*clip),
                SpeechItem::PauseMs(_) => None,
            })
            .collect()
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn clip_table_has_expected_count_and_order() {
        assert_eq!(ALL_CLIPS.len(), CLIP_COUNT);
        assert_eq!(ALL_CLIPS[0], ClipId::LeadOutdoor);
        assert_eq!(ALL_CLIPS[26], ClipId::TrendSteady);
        assert_eq!(ALL_CLIPS[27], ClipId::SignPlus);
        assert_eq!(ALL_CLIPS[74], ClipId::FracTenthMany);
        assert_eq!(ALL_CLIPS[75], ClipId::UnitDeg1);
        assert_eq!(ALL_CLIPS[98], ClipId::UnitMmhg5_0);
        assert_eq!(ALL_CLIPS[99], ClipId::HolNewYear);
        assert_eq!(ALL_CLIPS[138], ClipId::HolMothersDay);
        for (index, clip) in ALL_CLIPS.iter().enumerate() {
            assert_eq!(*clip as usize, index);
        }
    }

    #[test]
    fn temperature_uses_russian_plural_forms_and_signs() {
        assert_eq!(
            clips(&temperature_items(0.0, false)),
            [ClipId::Num0, ClipId::UnitDeg5_0]
        );
        assert_eq!(
            clips(&temperature_items(1.0, false)),
            [ClipId::SignPlus, ClipId::Num1M, ClipId::UnitDeg1]
        );
        assert_eq!(
            clips(&temperature_items(2.0, false)),
            [ClipId::SignPlus, ClipId::Num2M, ClipId::UnitDeg2_4]
        );
        assert_eq!(
            clips(&temperature_items(5.0, false)),
            [ClipId::SignPlus, ClipId::Num5, ClipId::UnitDeg5_0]
        );
        assert_eq!(
            clips(&temperature_items(11.0, false)),
            [ClipId::SignPlus, ClipId::Num11, ClipId::UnitDeg5_0]
        );
        assert_eq!(
            clips(&temperature_items(21.0, false)),
            [
                ClipId::SignPlus,
                ClipId::Num20,
                ClipId::Num1M,
                ClipId::UnitDeg1
            ]
        );
        assert_eq!(
            clips(&temperature_items(-2.4, true)),
            [
                ClipId::SignMinus,
                ClipId::Num2F,
                ClipId::FracWholeMany,
                ClipId::Num4,
                ClipId::FracTenthMany,
                ClipId::UnitDeg2_4,
            ]
        );
    }

    #[test]
    fn pressure_units_are_converted() {
        assert_eq!(
            clips(&pressure_items(1013.0, PressureUnit::Hectopascal)),
            [
                ClipId::Num1F,
                ClipId::Thou1,
                ClipId::Num13,
                ClipId::UnitHpa5_0
            ]
        );
        assert_eq!(
            clips(&pressure_items(1013.25, PressureUnit::Pascal)),
            [
                ClipId::Num100,
                ClipId::Num1F,
                ClipId::Thou1,
                ClipId::Num300,
                ClipId::Num20,
                ClipId::Num5,
                ClipId::UnitPa5_0,
            ]
        );
        assert_eq!(
            clips(&pressure_items(1013.25, PressureUnit::Kilopascal)),
            [
                ClipId::Num100,
                ClipId::Num1F,
                ClipId::FracWhole1,
                ClipId::Num3,
                ClipId::FracTenthMany,
                ClipId::UnitKpa2_4,
            ]
        );
        assert_eq!(
            clips(&pressure_items(1013.25, PressureUnit::MillimetreOfMercury)),
            [ClipId::Num700, ClipId::Num60, ClipId::UnitMmhg5_0]
        );
    }

    #[test]
    fn decimal_units_use_fractional_forms() {
        let mut temperature = Vec::new();
        push_temperature(&mut temperature, 21.0, true);
        assert!(temperature.contains(&SpeechItem::Clip(ClipId::UnitDeg1)));

        let mut wind_ms = Vec::new();
        push_wind(&mut wind_ms, 3.0, WindSpeedUnit::MetresPerSecond);
        assert!(wind_ms.contains(&SpeechItem::Clip(ClipId::UnitMs2_4)));

        let mut wind_kmh = Vec::new();
        push_wind(&mut wind_kmh, 3.0, WindSpeedUnit::KilometresPerHour);
        assert!(wind_kmh.contains(&SpeechItem::Clip(ClipId::UnitKmh2_4)));
    }

    fn temperature_items(celsius: f32, detailed: bool) -> Vec<SpeechItem> {
        let mut items = Vec::new();
        push_temperature(&mut items, celsius, detailed);
        items
    }

    fn pressure_items(pressure_hpa: f32, unit: PressureUnit) -> Vec<SpeechItem> {
        let mut items = Vec::new();
        push_pressure(&mut items, pressure_hpa, unit);
        items
    }

    #[test]
    fn easter_and_moving_holidays_are_calculated() {
        assert_eq!(holiday_for_date(date(2026, 4, 12)), Some(ClipId::HolEaster));
        assert_eq!(
            holiday_for_date(date(2026, 9, 13)),
            Some(ClipId::HolProgrammersDay)
        );
        assert_eq!(
            holiday_for_date(date(2028, 9, 12)),
            Some(ClipId::HolProgrammersDay)
        );
        assert_eq!(
            holiday_for_date(date(2026, 11, 29)),
            Some(ClipId::HolMothersDay)
        );
        assert_eq!(
            holiday_for_date(date(2026, 1, 18)),
            Some(ClipId::HolWorldSnowDay)
        );
    }

    #[test]
    fn fixed_holidays_are_calculated() {
        assert_eq!(
            holiday_for_date(date(2026, 12, 1)),
            Some(ClipId::HolPermKraiDay)
        );
        assert_eq!(
            holiday_for_date(date(2026, 5, 9)),
            Some(ClipId::HolVictoryDay)
        );
        assert_eq!(holiday_for_date(date(2026, 3, 9)), None);
    }

    #[test]
    fn full_summary_has_values_without_qualifiers() {
        let summary = build_weather_summary(&WeatherSpeechInput {
            outdoor_c: Some(2.0),
            outdoor_feels_c: Some(-1.0),
            weather_code: Some(61),
            wind_ms: Some(3.0),
            indoor_c: Some(21.0),
            indoor_humidity_pct: Some(65.0),
            pressure_hpa: Some(1013.0),
            pressure_trend: -1,
            local_date: Some((2026, 5, 9)),
            detailed_temp: false,
            wind_unit: WindSpeedUnit::MetresPerSecond,
            pressure_unit: PressureUnit::Hectopascal,
        });
        let actual = clips(&summary);
        assert_eq!(actual.first(), Some(&ClipId::LeadOutdoor));
        assert!(actual.contains(&ClipId::WeatherRain));
        assert!(actual.contains(&ClipId::LeadFeels));
        assert!(actual.contains(&ClipId::LeadWind));
        assert!(actual.contains(&ClipId::LeadHumidity));
        assert!(actual.contains(&ClipId::LeadPressure));
        assert!(!actual.contains(&ClipId::ClimateHumid));
        assert!(!actual.contains(&ClipId::TrendFalling));
        assert!(actual.contains(&ClipId::HolVictoryDay));
        assert!(summary.contains(&SpeechItem::PauseMs(220)));
        assert!(summary.contains(&SpeechItem::PauseMs(300)));
        assert!(!matches!(summary.last(), Some(SpeechItem::PauseMs(_))));
    }
}
