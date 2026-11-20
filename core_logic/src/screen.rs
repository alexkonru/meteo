//! Экран станции.

use serde::{Deserialize, Serialize};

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
