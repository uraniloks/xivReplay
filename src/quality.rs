use crate::monitors::Monitor;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Small,
    Balanced,
    High,
    Maximum,
    // Older configs only have a numeric bitrate. Preserve it until the
    // selected monitor is known, including values outside the preset range.
    #[default]
    Custom,
}

impl Quality {
    pub const PRESETS: [Self; 4] = [Self::Small, Self::Balanced, Self::High, Self::Maximum];

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "Экономия",
            Self::Balanced => "Баланс",
            Self::High => "Высокое",
            Self::Maximum => "Максимум",
            Self::Custom => "Вручную",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Small => "Небольшие файлы, меньше деталей в движении",
            Self::Balanced => "Для повседневных клипов и переписки",
            Self::High => "Чёткая картинка в динамичных играх",
            Self::Maximum => "Больше деталей и самые крупные файлы",
            Self::Custom => "Свой битрейт из настроек",
        }
    }

    pub fn bitrate(self, monitor: &Monitor, fps: u32, manual: u32, software: bool) -> u32 {
        let [left, top, right, bottom] = monitor.rect;
        let mut pixels = i64::from(right - left) * i64::from(bottom - top);
        let mut fps = fps;
        if software {
            pixels = pixels.min(1920 * 1080);
            fps = fps.min(30);
        }
        let rates = match pixels {
            ..=1_100_000 => [4, 6, 9, 15],
            1_100_001..=2_200_000 => [6, 12, 16, 25],
            2_200_001..=4_200_000 => [10, 16, 24, 40],
            _ => [18, 32, 55, 80],
        };
        let rate = match self {
            Self::Small => rates[0],
            Self::Balanced => rates[1],
            Self::High => rates[2],
            Self::Maximum => rates[3],
            Self::Custom => return manual,
        };
        // More frames benefit from extra bandwidth, but adjacent frames
        // share most of their information. 30 fps uses about 2/3 of 60 fps.
        ((rate * (fps + 30) + 45) / 90).clamp(2, 100)
    }
}

pub fn clip_megabytes(mbps: u32, seconds: u32) -> u32 {
    // Decimal MB, including the one AAC track in the exported MP4.
    ((mbps * 1000 + 192) * seconds + 4000) / 8000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_adapt_to_the_selected_screen_but_custom_values_are_exact() {
        let mut screen = Monitor {
            adapter: 0,
            output: 1,
            vendor_id: 0x10de,
            label: String::new(),
            rect: [-2560, 0, 0, 1440],
        };
        assert_eq!(Quality::High.bitrate(&screen, 60, 12, false), 24);
        assert_eq!(Quality::High.bitrate(&screen, 30, 12, false), 16);
        assert_eq!(clip_megabytes(24, 60), 181);
        assert_eq!(clip_megabytes(24, 180), 544);
        screen.rect = [0, 0, 1920, 1080];
        assert_eq!(Quality::High.bitrate(&screen, 60, 24, false), 16);
        assert_eq!(Quality::Custom.bitrate(&screen, 30, 37, true), 37);
        screen.rect = [0, 0, 3840, 2160];
        assert_eq!(Quality::Maximum.bitrate(&screen, 120, 10, false), 100);
        assert_eq!(Quality::High.bitrate(&screen, 60, 10, true), 11);
    }
}
