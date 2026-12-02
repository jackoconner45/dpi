// The `system` theme: dpi's colors derived from the terminal's own theme, ported from
// `modes/interactive/theme/system-theme.ts`.
//
// Every token belongs to a color family (its hue) and has contrast rules: it must reach a contrast
// level on the background and on the panels it is drawn on. Hue and saturation come from the
// terminal's palette color for the family's ANSI slot, or from the family's own hue when the
// terminal reports no palette. Lightness comes from the rules alone.

use std::collections::BTreeMap;

use dpi_tui::colors::{
    color_to_okhsl, color_to_oklch, color_to_rgb, okhsl_color, oklch_color, rgb_color,
};
use dpi_tui::js_number::js_round;
use dpi_tui::oklab::oklab_to_okhsl_lightness;
use dpi_tui::terminal_colors::RgbColor;

use crate::modes::interactive::theme::theme::{ThemeAppearance, ThemeColorValue};
use crate::modes::interactive::theme::theme_tokens::THEME_TOKENS;

/// Reserved name for the dynamically generated system theme.
pub const SYSTEM_THEME_NAME: &str = "system";

#[derive(Clone, Copy, Debug)]
struct Family {
    hue: f64,
    saturation_min: f64,
    saturation_max: f64,
    slot: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum FamilyName {
    Neutral,
    Blue,
    Green,
    Red,
    Yellow,
    Orange,
    Violet,
    Calamine,
    ThinkingSlate,
    ThinkingBlue,
    ThinkingPeriwinkle,
    ThinkingViolet,
    ThinkingMagenta,
    ThinkingRed,
}

fn family_spec(name: FamilyName) -> Family {
    match name {
        FamilyName::Neutral => Family {
            hue: 231.49,
            saturation_min: 0.02,
            saturation_max: 0.08,
            slot: 8,
        },
        FamilyName::Blue => Family {
            hue: 231.49,
            saturation_min: 0.1,
            saturation_max: 0.68,
            slot: 4,
        },
        FamilyName::Green => Family {
            hue: 158.68,
            saturation_min: 0.1,
            saturation_max: 0.76,
            slot: 2,
        },
        FamilyName::Red => Family {
            hue: 20.0,
            saturation_min: 0.1,
            saturation_max: 0.92,
            slot: 1,
        },
        FamilyName::Yellow => Family {
            hue: 82.36,
            saturation_min: 0.5,
            saturation_max: 1.0,
            slot: 3,
        },
        FamilyName::Orange => Family {
            hue: 52.0,
            saturation_min: 0.12,
            saturation_max: 0.85,
            slot: 3,
        },
        FamilyName::Violet => Family {
            hue: 295.0,
            saturation_min: 0.2,
            saturation_max: 0.6,
            slot: 5,
        },
        FamilyName::Calamine => Family {
            hue: 202.43,
            saturation_min: 0.1,
            saturation_max: 0.74,
            slot: 6,
        },
        FamilyName::ThinkingSlate => Family {
            hue: 231.49,
            saturation_min: 0.08,
            saturation_max: 0.2,
            slot: 4,
        },
        FamilyName::ThinkingBlue => Family {
            hue: 231.49,
            saturation_min: 0.2,
            saturation_max: 0.45,
            slot: 4,
        },
        FamilyName::ThinkingPeriwinkle => Family {
            hue: 263.25,
            saturation_min: 0.3,
            saturation_max: 0.6,
            slot: 6,
        },
        FamilyName::ThinkingViolet => Family {
            hue: 295.0,
            saturation_min: 0.4,
            saturation_max: 0.75,
            slot: 5,
        },
        FamilyName::ThinkingMagenta => Family {
            hue: 337.5,
            saturation_min: 0.5,
            saturation_max: 0.85,
            slot: 13,
        },
        FamilyName::ThinkingRed => Family {
            hue: 20.0,
            saturation_min: 0.95,
            saturation_max: 1.0,
            slot: 1,
        },
    }
}

fn token_family(token: &str) -> Option<FamilyName> {
    Some(match token {
        "selectedBg" | "userMessageBg" => FamilyName::Blue,
        "searchMatchBg" => FamilyName::Orange,
        "customMessageBg" => FamilyName::Violet,
        "toolPendingBg" => FamilyName::Neutral,
        "toolSuccessBg" => FamilyName::Green,
        "toolErrorBg" => FamilyName::Red,
        "text" | "userMessageText" | "customMessageText" | "toolTitle" | "syntaxOperator"
        | "syntaxPunctuation" | "muted" | "dim" | "thinkingText" | "toolOutput" | "mdLinkUrl"
        | "mdQuote" | "mdQuoteBorder" | "mdHr" | "mdCodeBlockBorder" | "toolDiffContext"
        | "syntaxComment" | "scrollbarTrack" | "scrollbarThumb" | "searchMatchText"
        | "borderMuted" | "thinkingOff" => FamilyName::Neutral,
        "accent" | "borderAccent" | "customMessageLabel" | "mdCode" | "mdListBullet"
        | "syntaxType" => FamilyName::Violet,
        "border" | "mdLink" | "syntaxKeyword" => FamilyName::Blue,
        "syntaxVariable" => FamilyName::Calamine,
        "success" | "mdCodeBlock" | "toolDiffAdded" | "bashMode" | "syntaxNumber" => {
            FamilyName::Green
        }
        "error" | "toolDiffRemoved" => FamilyName::Red,
        "warning" | "mdHeading" | "syntaxFunction" => FamilyName::Yellow,
        "syntaxString" => FamilyName::Orange,
        "thinkingMinimal" => FamilyName::ThinkingSlate,
        "thinkingLow" => FamilyName::ThinkingBlue,
        "thinkingMedium" => FamilyName::ThinkingPeriwinkle,
        "thinkingHigh" => FamilyName::ThinkingViolet,
        "thinkingXhigh" => FamilyName::ThinkingMagenta,
        "thinkingMax" => FamilyName::ThinkingRed,
        _ => return None,
    })
}

fn token_slot_override(token: &str) -> Option<u8> {
    match token {
        "syntaxString" => Some(2),
        "syntaxNumber" => Some(5),
        "searchMatchBg" => Some(3),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct Curve {
    coefficients: [f64; 6],
    reachable: [f64; 2],
}

#[derive(Clone, Copy, Debug)]
enum Level {
    Panel,
    Track,
    Thinking0,
    Thinking1,
    Thinking2,
    Thinking3,
    Thinking4,
    Thinking5,
    Thinking6,
    Subtle,
    Thumb,
    Readable,
    Emphasis,
    TextOnPanel,
    Text,
}

fn level_curve(level: Level, appearance: ThemeAppearance) -> Curve {
    match (level, appearance) {
        (Level::Panel, ThemeAppearance::Dark) => Curve {
            coefficients: [0.29131, -0.39746, 2.33185, -0.85524, -1.2076, 0.86276],
            reachable: [0.0, 0.979],
        },
        (Level::Panel, ThemeAppearance::Light) => Curve {
            coefficients: [-3.74073, 27.94549, -78.44258, 112.6798, -79.60015, 22.11277],
            reachable: [0.348, 1.0],
        },
        (Level::Track, ThemeAppearance::Dark) => Curve {
            coefficients: [0.39028, -0.23015, 0.83573, 2.43829, -4.38292, 2.01582],
            reachable: [0.0, 0.946],
        },
        (Level::Track, ThemeAppearance::Light) => Curve {
            coefficients: [
                -5.24921, 38.37322, -107.28833, 152.10005, -106.17127, 29.18061,
            ],
            reachable: [0.368, 1.0],
        },
        (Level::Thinking0, ThemeAppearance::Dark) => Curve {
            coefficients: [0.52988, -0.05809, -0.30924, 4.63567, -6.52933, 2.89108],
            reachable: [0.0, 0.873],
        },
        (Level::Thinking0, ThemeAppearance::Light) => Curve {
            coefficients: [
                -28.27749, 182.85284, -469.62416, 603.15916, -384.59976, 97.35147,
            ],
            reachable: [0.51, 1.0],
        },
        (Level::Thinking1, ThemeAppearance::Dark) => Curve {
            coefficients: [0.55278, -0.03667, -0.45659, 4.95347, -6.90265, 3.0706],
            reachable: [0.0, 0.858],
        },
        (Level::Thinking1, ThemeAppearance::Light) => Curve {
            coefficients: [
                -37.10484, 235.86282, -596.62344, 754.3633, -474.00763, 118.3551,
            ],
            reachable: [0.535, 1.0],
        },
        (Level::Thinking2, ThemeAppearance::Dark) => Curve {
            coefficients: [0.57486, -0.01765, -0.58987, 5.25227, -7.27175, 3.25532],
            reachable: [0.0, 0.842],
        },
        (Level::Thinking2, ThemeAppearance::Light) => Curve {
            coefficients: [
                -59.89653, 377.05024, -945.07843, 1182.03145, -734.96375, 181.68658,
            ],
            reachable: [0.556, 1.0],
        },
        (Level::Thinking3, ThemeAppearance::Dark) => Curve {
            coefficients: [0.59621, -0.00062, -0.71148, 5.53588, -7.6392, 3.44606],
            reachable: [0.0, 0.827],
        },
        (Level::Thinking3, ThemeAppearance::Light) => Curve {
            coefficients: [
                -72.07122,
                445.84082,
                -1099.57352,
                1353.88793,
                -829.53392,
                202.26164,
            ],
            reachable: [0.58, 1.0],
        },
        (Level::Thinking4, ThemeAppearance::Dark) => Curve {
            coefficients: [0.61691, 0.01462, -0.82288, 5.80651, -8.00641, 3.64333],
            reachable: [0.0, 0.811],
        },
        (Level::Thinking4, ThemeAppearance::Light) => Curve {
            coefficients: [
                -110.14338,
                674.21488,
                -1645.75941,
                2004.32367,
                -1215.15899,
                293.3183,
            ],
            reachable: [0.6, 1.0],
        },
        (Level::Thinking5, ThemeAppearance::Dark) => Curve {
            coefficients: [0.63702, 0.02826, -0.92498, 6.06465, -8.37246, 3.84651],
            reachable: [0.0, 0.795],
        },
        (Level::Thinking5, ThemeAppearance::Light) => Curve {
            coefficients: [
                -175.47701,
                1063.54495,
                -2570.70594,
                3098.80776,
                -1860.15527,
                444.76392,
            ],
            reachable: [0.62, 1.0],
        },
        (Level::Thinking6, ThemeAppearance::Dark) => Curve {
            coefficients: [0.65658, 0.04044, -1.01835, 6.30989, -8.73529, 4.05439],
            reachable: [0.0, 0.779],
        },
        (Level::Thinking6, ThemeAppearance::Light) => Curve {
            coefficients: [
                -183.81712,
                1094.70055,
                -2602.68539,
                3088.71276,
                -1826.91131,
                430.75931,
            ],
            reachable: [0.643, 1.0],
        },
        (Level::Subtle, ThemeAppearance::Dark) => Curve {
            coefficients: [0.56762, -0.02475, -0.5383, 5.12628, -7.10931, 3.17324],
            reachable: [0.0, 0.848],
        },
        (Level::Subtle, ThemeAppearance::Light) => Curve {
            coefficients: [
                -232.85459,
                1376.54473,
                -3249.11801,
                3827.91186,
                -2248.29472,
                526.55751,
            ],
            reachable: [0.657, 1.0],
        },
        (Level::Thumb, ThemeAppearance::Dark) => Curve {
            coefficients: [0.60323, 0.00278, -0.73328, 5.57157, -7.68067, 3.46933],
            reachable: [0.0, 0.823],
        },
        (Level::Thumb, ThemeAppearance::Light) => Curve {
            coefficients: [
                -82.89897,
                511.01355,
                -1255.98095,
                1540.76821,
                -940.68087,
                228.58523,
            ],
            reachable: [0.586, 1.0],
        },
        (Level::Readable, ThemeAppearance::Dark) => Curve {
            coefficients: [0.66937, 0.04704, -1.06871, 6.43941, -8.9332, 4.17229],
            reachable: [0.0, 0.77],
        },
        (Level::Readable, ThemeAppearance::Light) => Curve {
            coefficients: [
                -1554.52576,
                8733.56817,
                -19604.93507,
                21977.72696,
                -12300.99599,
                2749.81288,
            ],
            reachable: [0.751, 1.0],
        },
        (Level::Emphasis, ThemeAppearance::Dark) => Curve {
            coefficients: [0.7303, 0.07695, -1.31626, 7.1681, -10.14436, 4.92846],
            reachable: [0.0, 0.712],
        },
        (Level::Emphasis, ThemeAppearance::Light) => Curve {
            coefficients: [
                -4948.31942,
                26870.91986,
                -58334.48399,
                63280.17197,
                -34298.01053,
                7430.30146,
            ],
            reachable: [0.811, 1.0],
        },
        (Level::TextOnPanel, ThemeAppearance::Dark) => Curve {
            coefficients: [0.86713, 0.05232, -0.89428, 4.79014, -5.5432, 1.75023],
            reachable: [0.0, 0.542],
        },
        (Level::TextOnPanel, ThemeAppearance::Light) => Curve {
            coefficients: [
                -8570.89457,
                43954.60805,
                -90084.00702,
                92220.6791,
                -47152.15802,
                9632.27113,
            ],
            reachable: [0.867, 1.0],
        },
        (Level::Text, ThemeAppearance::Dark) => Curve {
            coefficients: [0.89242, 0.02311, -0.44862, 2.34417, -0.06084, -2.63844],
            reachable: [0.0, 0.5],
        },
        (Level::Text, ThemeAppearance::Light) => Curve {
            coefficients: [
                -2004.67048,
                6664.47299,
                -6060.70202,
                -1792.61209,
                5133.82359,
                -1939.85583,
            ],
            reachable: [0.894, 1.0],
        },
    }
}

struct Rule {
    token: &'static str,
    on: &'static [&'static str],
    level: Level,
}

const TOOL_PANELS: &[&str] = &["toolPendingBg", "toolSuccessBg", "toolErrorBg"];
const BG_ONLY: &[&str] = &["background"];
const BG_AND_SELECTED_AND_TOOLS: &[&str] = &[
    "background",
    "selectedBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const BG_SELECTED_CUSTOM_TOOLS: &[&str] = &[
    "background",
    "selectedBg",
    "customMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const BG_AND_MESSAGE_PANELS: &[&str] = &["background", "userMessageBg", "customMessageBg"];
const BG_AND_MESSAGE_AND_TOOL_PANELS: &[&str] = &[
    "background",
    "userMessageBg",
    "customMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const BG_AND_TOOLS: &[&str] = &[
    "background",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const CUSTOM_AND_TOOLS: &[&str] = &[
    "customMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const BG_CUSTOM_SELECTED_TOOLS: &[&str] = &[
    "background",
    "customMessageBg",
    "selectedBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
];
const SELECTED_ONLY: &[&str] = &["selectedBg"];
const USER_MSG_ONLY: &[&str] = &["userMessageBg"];
const SEARCH_MATCH_ONLY: &[&str] = &["searchMatchBg"];
const SCROLLBAR_TRACK_ONLY: &[&str] = &["scrollbarTrack"];

const PANELS: &[&str] = &[
    "userMessageBg",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
    "selectedBg",
    "searchMatchBg",
    "customMessageBg",
];

const FOREGROUND_TOKENS: &[&str] = &["text", "userMessageText", "toolTitle"];
const FOREGROUND_LEVEL: Level = Level::Emphasis;
const TEXT_MINIMUM_WCAG_CONTRAST: f64 = 4.5;

fn all_rules() -> Vec<Rule> {
    let mut rules = Vec::new();
    for panel in PANELS {
        rules.push(Rule {
            token: panel,
            on: BG_ONLY,
            level: Level::Panel,
        });
    }
    rules.push(Rule {
        token: "text",
        on: BG_ONLY,
        level: Level::Text,
    });
    rules.push(Rule {
        token: "text",
        on: SELECTED_ONLY,
        level: Level::TextOnPanel,
    });
    rules.push(Rule {
        token: "userMessageText",
        on: USER_MSG_ONLY,
        level: Level::TextOnPanel,
    });
    rules.push(Rule {
        token: "toolTitle",
        on: TOOL_PANELS,
        level: Level::TextOnPanel,
    });
    for token in ["accent", "success", "error", "warning"] {
        rules.push(Rule {
            token,
            on: BG_AND_SELECTED_AND_TOOLS,
            level: Level::Readable,
        });
    }
    rules.push(Rule {
        token: "muted",
        on: BG_SELECTED_CUSTOM_TOOLS,
        level: Level::Readable,
    });
    rules.push(Rule {
        token: "dim",
        on: BG_SELECTED_CUSTOM_TOOLS,
        level: Level::Subtle,
    });
    rules.push(Rule {
        token: "thinkingText",
        on: BG_ONLY,
        level: Level::Readable,
    });
    rules.push(Rule {
        token: "customMessageText",
        on: CUSTOM_AND_TOOLS,
        level: Level::Readable,
    });
    rules.push(Rule {
        token: "customMessageLabel",
        on: BG_CUSTOM_SELECTED_TOOLS,
        level: Level::Readable,
    });
    rules.push(Rule {
        token: "toolOutput",
        on: BG_AND_TOOLS,
        level: Level::Readable,
    });
    for token in [
        "mdHeading",
        "mdLink",
        "mdLinkUrl",
        "mdCode",
        "mdQuote",
        "mdCodeBlockBorder",
        "mdListBullet",
    ] {
        rules.push(Rule {
            token,
            on: BG_AND_MESSAGE_PANELS,
            level: Level::Readable,
        });
    }
    rules.push(Rule {
        token: "mdCodeBlock",
        on: BG_AND_MESSAGE_AND_TOOL_PANELS,
        level: Level::Readable,
    });
    for token in ["toolDiffAdded", "toolDiffRemoved", "toolDiffContext"] {
        rules.push(Rule {
            token,
            on: BG_AND_TOOLS,
            level: Level::Readable,
        });
    }
    for token in [
        "syntaxComment",
        "syntaxKeyword",
        "syntaxFunction",
        "syntaxVariable",
        "syntaxString",
        "syntaxNumber",
        "syntaxType",
        "syntaxOperator",
        "syntaxPunctuation",
    ] {
        rules.push(Rule {
            token,
            on: BG_AND_MESSAGE_AND_TOOL_PANELS,
            level: Level::Readable,
        });
    }
    rules.push(Rule {
        token: "searchMatchText",
        on: SEARCH_MATCH_ONLY,
        level: Level::Readable,
    });
    for token in ["bashMode", "border", "borderAccent"] {
        rules.push(Rule {
            token,
            on: BG_ONLY,
            level: Level::Readable,
        });
    }
    rules.push(Rule {
        token: "borderMuted",
        on: BG_ONLY,
        level: Level::Subtle,
    });
    for token in ["mdQuoteBorder", "mdHr"] {
        rules.push(Rule {
            token,
            on: BG_AND_MESSAGE_AND_TOOL_PANELS,
            level: Level::Readable,
        });
    }
    rules.push(Rule {
        token: "scrollbarTrack",
        on: BG_ONLY,
        level: Level::Track,
    });
    rules.push(Rule {
        token: "scrollbarThumb",
        on: SCROLLBAR_TRACK_ONLY,
        level: Level::Thumb,
    });
    for (token, level) in [
        ("thinkingOff", Level::Thinking0),
        ("thinkingMinimal", Level::Thinking1),
        ("thinkingLow", Level::Thinking2),
        ("thinkingMedium", Level::Thinking3),
        ("thinkingHigh", Level::Thinking4),
        ("thinkingXhigh", Level::Thinking5),
        ("thinkingMax", Level::Thinking6),
    ] {
        rules.push(Rule {
            token,
            on: BG_ONLY,
            level,
        });
    }
    rules
}

fn solve_order(rules: &[Rule]) -> Vec<&'static str> {
    fn visit(token: &'static str, rules: &[Rule], order: &mut Vec<&'static str>) {
        if order.contains(&token) {
            return;
        }
        for rule in rules {
            if rule.token != token {
                continue;
            }
            for &surface in rule.on {
                if surface != "background" {
                    visit(surface, rules, order);
                }
            }
        }
        order.push(token);
    }
    let mut order = Vec::new();
    for rule in rules {
        visit(rule.token, rules, &mut order);
    }
    order
}

/// Input to `generate_system_theme_colors`.
#[derive(Clone, Debug, Default)]
pub struct SystemThemeInput<'a> {
    /// Terminal default foreground color (OSC 10).
    pub foreground: Option<RgbColor>,
    /// Terminal default background color (OSC 11).
    pub background: Option<RgbColor>,
    /// Terminal ANSI palette colors 0-15 (OSC 4).
    pub palette: Option<&'a [RgbColor]>,
    /// Saturation multiplier from 0 (grayscale) to 1. Defaults to 1.0 when `None`.
    pub saturation: Option<f64>,
    /// Appearance hint when the terminal did not report its background.
    pub appearance_hint: Option<ThemeAppearance>,
}

/// Generated system theme colors and faint token metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemThemeColors {
    /// Resolved token values (`#rrggbb`, palette index, or `""` for terminal default).
    pub colors: BTreeMap<String, ThemeColorValue>,
    /// Foreground tokens rendered faint (`\x1b[2m`) when the terminal reported no colors.
    pub dim: Vec<String>,
    /// Detected or hinted appearance.
    pub appearance: Option<ThemeAppearance>,
}

fn oklab_lightness(color: RgbColor) -> f64 {
    color_to_oklch(dpi_tui::colors::Color::Rgb(color)).l
}

/// WCAG 2 relative luminance.
#[must_use]
pub fn relative_luminance(color: RgbColor) -> f64 {
    let linear = |channel: f64| -> f64 {
        let value = channel / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

/// WCAG 2 contrast ratio, 1-21.
#[must_use]
pub fn wcag_contrast(first: RgbColor, second: RgbColor) -> f64 {
    let a = relative_luminance(first);
    let b = relative_luminance(second);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Whether a terminal is dark or light from its reported colors.
#[must_use]
pub fn terminal_appearance(background: RgbColor, foreground: Option<RgbColor>) -> ThemeAppearance {
    let white = RgbColor {
        r: 255.0,
        g: 255.0,
        b: 255.0,
    };
    let black = RgbColor {
        r: 0.0,
        g: 0.0,
        b: 0.0,
    };
    let white_contrast = wcag_contrast(white, background);
    let black_contrast = wcag_contrast(black, background);
    if let Some(foreground) = foreground {
        let foreground_l = oklab_lightness(foreground);
        let background_l = oklab_lightness(background);
        if (foreground_l - background_l).abs() > 0.05 {
            let appearance = if foreground_l > background_l {
                ThemeAppearance::Dark
            } else {
                ThemeAppearance::Light
            };
            let best = if appearance == ThemeAppearance::Dark {
                white_contrast
            } else {
                black_contrast
            };
            if best >= TEXT_MINIMUM_WCAG_CONTRAST {
                return appearance;
            }
        }
    }
    if white_contrast >= black_contrast {
        ThemeAppearance::Dark
    } else {
        ThemeAppearance::Light
    }
}

fn hex_of(color: RgbColor) -> String {
    let r = js_round(color.r).clamp(0.0, 255.0) as u8;
    let g = js_round(color.g).clamp(0.0, 255.0) as u8;
    let b = js_round(color.b).clamp(0.0, 255.0) as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn bell_weight(lightness: f64) -> f64 {
    let gaussian = |x: f64| -> f64 { (-((x - 0.5).powi(2)) / (2.0 * 0.25_f64.powi(2))).exp() };
    let zero = gaussian(0.0);
    (gaussian(lightness) - zero) / (1.0 - zero)
}

fn saturation_curve(family: Family, lightness: f64) -> f64 {
    let floor = if family.saturation_max > 0.0 {
        family.saturation_min / family.saturation_max
    } else {
        1.0
    };
    floor + (1.0 - floor) * bell_weight(lightness)
}

fn level_target(level: Level, appearance: ThemeAppearance, surface_l: f64) -> Option<f64> {
    let curve = level_curve(level, appearance);
    if surface_l < curve.reachable[0] || surface_l > curve.reachable[1] {
        return None;
    }
    let mut sum = 0.0;
    for (power, coefficient) in curve.coefficients.iter().enumerate() {
        sum += coefficient * surface_l.powi(power as i32);
    }
    Some(sum)
}

#[derive(Clone, Copy, Debug)]
struct SourceColor {
    h: f64,
    s: f64,
    l: f64,
    chroma: f64,
}

fn source_of(color: RgbColor) -> SourceColor {
    let c = dpi_tui::colors::Color::Rgb(color);
    let okhsl = color_to_okhsl(c);
    let oklch = color_to_oklch(c);
    SourceColor {
        h: okhsl.h,
        s: okhsl.s,
        l: okhsl.l,
        chroma: oklch.c,
    }
}

fn okhsl_rgb(h: f64, s: f64, l: f64) -> RgbColor {
    let clamped_s = s.clamp(0.0, 1.0);
    let clamped_l = l.clamp(0.0, 1.0);
    okhsl_color(h, clamped_s, clamped_l)
        .map(color_to_rgb)
        .unwrap_or(RgbColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
        })
}

fn anchored(source: SourceColor, family: Family, lightness: f64, saturation: f64) -> RgbColor {
    let anchor = saturation_curve(family, source.l);
    let falloff = if anchor > 0.0 {
        (saturation_curve(family, lightness) / anchor).min(1.0)
    } else {
        1.0
    };
    let color = okhsl_rgb(source.h, source.s * falloff * saturation, lightness);
    let cap = source.chroma * falloff * saturation;
    let oklch = color_to_oklch(dpi_tui::colors::Color::Rgb(color));
    if oklch.c <= cap {
        color
    } else {
        oklch_color(oklch.l.clamp(0.0, 1.0), cap.max(0.0), source.h)
            .map(color_to_rgb)
            .unwrap_or(color)
    }
}

fn with_text_contrast(color: RgbColor, surfaces: &[RgbColor], lighter: bool) -> RgbColor {
    let meets = |candidate: RgbColor| -> bool {
        surfaces
            .iter()
            .all(|surface| wcag_contrast(candidate, *surface) >= TEXT_MINIMUM_WCAG_CONTRAST)
    };
    if meets(color) {
        return color;
    }
    let okhsl = color_to_okhsl(dpi_tui::colors::Color::Rgb(color));
    let at = |lightness: f64| okhsl_rgb(okhsl.h, okhsl.s, lightness);
    let extreme = if lighter { 1.0 } else { 0.0 };
    if !meets(at(extreme)) {
        return at(extreme);
    }
    let mut low = okhsl.l;
    let mut high = extreme;
    for _ in 0..20 {
        let middle = (low + high) / 2.0;
        if meets(at(middle)) {
            high = middle;
        } else {
            low = middle;
        }
    }
    at(high)
}

fn indexed_colors(saturation: f64, appearance: Option<ThemeAppearance>) -> SystemThemeColors {
    let mut colors = BTreeMap::new();
    let mut dim = Vec::new();
    for (token, _) in THEME_TOKENS {
        let Some(family_name) = token_family(token) else {
            continue;
        };
        if PANELS.contains(token) {
            colors.insert((*token).to_owned(), ThemeColorValue::Text(String::new()));
            continue;
        }
        let neutral = family_name == FamilyName::Neutral;
        if !neutral && saturation > 0.0 {
            let slot = token_slot_override(token).unwrap_or_else(|| family_spec(family_name).slot);
            colors.insert((*token).to_owned(), ThemeColorValue::Index(slot));
        } else {
            colors.insert((*token).to_owned(), ThemeColorValue::Text(String::new()));
        }
        if neutral && !FOREGROUND_TOKENS.contains(token) {
            dim.push((*token).to_owned());
        }
    }
    SystemThemeColors {
        colors,
        dim,
        appearance,
    }
}

/// Generate the `system` theme's colors from the terminal's reported colors.
#[must_use]
pub fn generate_system_theme_colors(input: &SystemThemeInput<'_>) -> SystemThemeColors {
    let saturation = input.saturation.unwrap_or(1.0).clamp(0.0, 1.0);
    let Some(background) = input.background else {
        return indexed_colors(saturation, input.appearance_hint);
    };
    let palette: Option<Vec<SourceColor>> = input
        .palette
        .filter(|entries| entries.len() == 16)
        .map(|entries| entries.iter().copied().map(source_of).collect());

    let appearance = terminal_appearance(background, input.foreground);
    let lighter = appearance == ThemeAppearance::Dark;
    let extreme = if lighter { 1.0 } else { 0.0 };
    let background_l = oklab_lightness(background);
    let rules = all_rules();
    let order = solve_order(&rules);

    let paint = |token: &str, oklab_l: f64| -> RgbColor {
        let lightness = oklab_to_okhsl_lightness(oklab_l);
        let family_name = token_family(token).unwrap_or(FamilyName::Neutral);
        let family = family_spec(family_name);
        if let Some(palette) = &palette {
            let slot = token_slot_override(token).unwrap_or(family.slot) as usize;
            return anchored(palette[slot], family, lightness, saturation);
        }
        let s = (family.saturation_min
            + (family.saturation_max - family.saturation_min) * bell_weight(lightness))
            * saturation;
        okhsl_rgb(family.hue, s, lightness)
    };

    let readable_floor = match appearance {
        ThemeAppearance::Dark => Level::Readable,
        ThemeAppearance::Light => Level::Subtle,
    };

    let target = |level: Level, surface_l: f64, t: f64| -> Option<f64> {
        let reached = level_target(level, appearance, surface_l);
        if reached.is_none() && t == 0.0 {
            return None;
        }
        let distance = reached.unwrap_or(extreme) - surface_l;
        let floor =
            level_target(readable_floor, appearance, surface_l).unwrap_or(extreme) - surface_l;
        let compressed = if distance.abs() > floor.abs() {
            distance - (distance - floor) * t.min(1.0)
        } else {
            distance
        };
        Some(surface_l + compressed * (1.0 - (t - 1.0).max(0.0)))
    };

    let extreme_text = if lighter {
        RgbColor {
            r: 255.0,
            g: 255.0,
            b: 255.0,
        }
    } else {
        RgbColor {
            r: 0.0,
            g: 0.0,
            b: 0.0,
        }
    };
    let readable =
        |color: RgbColor| wcag_contrast(extreme_text, color) >= TEXT_MINIMUM_WCAG_CONTRAST;

    let limit_panel = |token: &str, l: f64| -> RgbColor {
        let color = paint(token, l);
        if readable(color) {
            return color;
        }
        let mut low = background_l;
        let mut high = l;
        for _ in 0..20 {
            let middle = (low + high) / 2.0;
            if readable(paint(token, middle)) {
                low = middle;
            } else {
                high = middle;
            }
        }
        paint(token, low)
    };

    let solve = |t: f64| -> Option<BTreeMap<&'static str, RgbColor>> {
        let mut colors = BTreeMap::new();
        colors.insert("background", background);
        for &token in &order {
            let mut targets = Vec::new();
            for rule in &rules {
                if rule.token != token {
                    continue;
                }
                for &surface in rule.on {
                    let surface_color = colors.get(surface).copied().unwrap_or(background);
                    let value = target(rule.level, oklab_lightness(surface_color), t)?;
                    if !(0.0..=1.0).contains(&value) {
                        return None;
                    }
                    targets.push(value);
                }
            }
            let l = if lighter {
                targets.into_iter().fold(f64::NEG_INFINITY, f64::max)
            } else {
                targets.into_iter().fold(f64::INFINITY, f64::min)
            };
            let color = if PANELS.contains(&token) {
                limit_panel(token, l)
            } else {
                paint(token, l)
            };
            colors.insert(token, color);
        }
        Some(colors)
    };

    let mut relaxation = 0.0;
    let solved = if let Some(colors) = solve(0.0) {
        colors
    } else {
        let mut low = 0.0;
        let mut high = 2.0;
        let mut best = solve(high).unwrap_or_default();
        for _ in 0..20 {
            let middle = (low + high) / 2.0;
            if let Some(attempt) = solve(middle) {
                high = middle;
                best = attempt;
            } else {
                low = middle;
            }
        }
        relaxation = high;
        best
    };

    let mut result = BTreeMap::new();
    for (token, _) in THEME_TOKENS {
        if let Some(color) = solved.get(token) {
            result.insert((*token).to_owned(), ThemeColorValue::Text(hex_of(*color)));
        } else {
            result.insert((*token).to_owned(), ThemeColorValue::Text(String::new()));
        }
    }

    for &token in FOREGROUND_TOKENS {
        let surfaces: Vec<RgbColor> = rules
            .iter()
            .filter(|rule| rule.token == token)
            .flat_map(|rule| rule.on.iter())
            .map(|&surface| solved.get(surface).copied().unwrap_or(background))
            .collect();
        let mut text = solved.get(token).copied();
        if let Some(foreground) = input.foreground {
            let targets: Option<Vec<f64>> = surfaces
                .iter()
                .map(|surface| target(FOREGROUND_LEVEL, oklab_lightness(*surface), relaxation))
                .filter(|value| value.is_some_and(|v| (0.0..=1.0).contains(&v)))
                .collect();
            if let Some(targets) = targets
                && targets.len() == surfaces.len()
            {
                let needed = if lighter {
                    targets.into_iter().fold(f64::NEG_INFINITY, f64::max)
                } else {
                    targets.into_iter().fold(f64::INFINITY, f64::min)
                };
                let foreground_l = oklab_lightness(foreground);
                let enough = if lighter {
                    foreground_l >= needed
                } else {
                    foreground_l <= needed
                };
                if enough {
                    result.insert(token.to_owned(), ThemeColorValue::Text(String::new()));
                    continue;
                }
                text = Some(anchored(
                    source_of(foreground),
                    family_spec(FamilyName::Neutral),
                    oklab_to_okhsl_lightness(needed),
                    saturation,
                ));
            }
        }
        if let Some(color) = text {
            let adjusted = with_text_contrast(color, &surfaces, lighter);
            result.insert(token.to_owned(), ThemeColorValue::Text(hex_of(adjusted)));
        }
    }

    // Ensure `rgb_color` import stays meaningful cleanly or remove unused warning cleanly:
    let _ = rgb_color;

    SystemThemeColors {
        colors: result,
        dim: Vec::new(),
        appearance: Some(appearance),
    }
}

#[cfg(test)]
mod tests {
    use dpi_tui::colors::parse_color;

    use super::*;

    fn dark_rgb() -> RgbColor {
        RgbColor {
            r: 24.0,
            g: 24.0,
            b: 37.0,
        }
    }

    fn light_rgb() -> RgbColor {
        RgbColor {
            r: 239.0,
            g: 241.0,
            b: 245.0,
        }
    }

    #[test]
    fn every_theme_token_is_mapped_to_a_family() {
        for (token, _) in THEME_TOKENS {
            assert!(
                token_family(token).is_some(),
                "missing system theme family for token {token}"
            );
        }
    }

    #[test]
    fn no_background_falls_back_to_indexed_colors_with_dim_neutrals() {
        let generated = generate_system_theme_colors(&SystemThemeInput {
            appearance_hint: Some(ThemeAppearance::Dark),
            ..SystemThemeInput::default()
        });
        assert_eq!(generated.appearance, Some(ThemeAppearance::Dark));
        assert_eq!(
            generated.colors.get("userMessageBg"),
            Some(&ThemeColorValue::Text(String::new()))
        );
        assert_eq!(
            generated.colors.get("accent"),
            Some(&ThemeColorValue::Index(5))
        );
        assert!(generated.dim.iter().any(|token| token == "muted"));
        assert!(!generated.dim.iter().any(|token| token == "text"));
    }

    #[test]
    fn dark_and_light_backgrounds_solve_readable_body_text() {
        for (bg, expected_appearance) in [
            (dark_rgb(), ThemeAppearance::Dark),
            (light_rgb(), ThemeAppearance::Light),
        ] {
            let generated = generate_system_theme_colors(&SystemThemeInput {
                background: Some(bg),
                ..SystemThemeInput::default()
            });
            assert_eq!(generated.appearance, Some(expected_appearance));
            assert!(generated.dim.is_empty());
            let ThemeColorValue::Text(text_hex) = generated.colors.get("text").unwrap() else {
                panic!("expected hex color for text");
            };
            let text_rgb = color_to_rgb(parse_color(text_hex).unwrap());
            assert!(wcag_contrast(text_rgb, bg) >= 4.5);
        }
    }

    #[test]
    fn mid_gray_relaxes_instead_of_failing() {
        let gray = RgbColor {
            r: 128.0,
            g: 128.0,
            b: 128.0,
        };
        let generated = generate_system_theme_colors(&SystemThemeInput {
            background: Some(gray),
            ..SystemThemeInput::default()
        });
        assert_eq!(generated.colors.len(), THEME_TOKENS.len());
    }

    #[test]
    fn saturation_zero_produces_grayscale_colors() {
        let generated = generate_system_theme_colors(&SystemThemeInput {
            background: Some(dark_rgb()),
            saturation: Some(0.0),
            ..SystemThemeInput::default()
        });
        let ThemeColorValue::Text(accent_hex) = generated.colors.get("accent").unwrap() else {
            panic!("expected hex accent");
        };
        let accent = color_to_rgb(parse_color(accent_hex).unwrap());
        assert!((accent.r - accent.g).abs() <= 1.0);
        assert!((accent.g - accent.b).abs() <= 1.0);
    }
}
