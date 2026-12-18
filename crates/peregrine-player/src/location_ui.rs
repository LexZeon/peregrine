//! 「定位」面板：盖在安卓画面上的一张卡片，设安卓里 GPS 报的位置（见 `peregrine_runtime::location`）。
//!
//! 可以粘贴地图上复制的「纬度, 经度」，也可以点一个常用地点；方向按钮每点一下朝那边挪一步。
//! 点卡片外面、按 Esc、点「关闭」都是关上。

use egui::{vec2, Align, CornerRadius, Id, Layout, Order, Rect, RichText, Sense};
use peregrine_runtime::location::{self, Status};

use crate::ui::theme::{self, DANGER, LINE, MUTED, RADIUS_LARGE, SCRIM, SURFACE, TEXT};

/// 方向按钮一下挪多远，米。
pub const STEP_M: f64 = 10.0;

/// 面板上点出来、要窗口去做的事。
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Close,
    /// 停在这里（纬度、经度）。
    Set(f64, f64),
    /// 往北、往东挪多少米（负数是南、西）。
    Nudge(f64, f64),
    /// 停在路线上现在走到的地方。
    Halt,
}

/// 常用地点：中文名、英文名、纬度、经度。
const PLACES: [(&str, &str, f64, f64); 15] = [
    ("北京天安门", "Beijing", 39.9087, 116.3975),
    ("上海外滩", "Shanghai", 31.2400, 121.4900),
    ("广州塔", "Guangzhou", 23.1064, 113.3245),
    ("深圳", "Shenzhen", 22.5431, 114.0579),
    ("成都", "Chengdu", 30.6574, 104.0805),
    ("香港", "Hong Kong", 22.2930, 114.1694),
    ("台北 101", "Taipei", 25.0340, 121.5645),
    ("东京涩谷", "Tokyo", 35.6595, 139.7005),
    ("首尔", "Seoul", 37.5636, 126.9826),
    ("新加坡", "Singapore", 1.2834, 103.8607),
    ("伦敦", "London", 51.5007, -0.1246),
    ("巴黎", "Paris", 48.8584, 2.2945),
    ("纽约", "New York", 40.7580, -73.9855),
    ("旧金山", "San Francisco", 37.8199, -122.4783),
    ("悉尼", "Sydney", -33.8568, 151.2153),
];

pub struct Panel {
    input: String,
    /// 刚打开时把光标放进输入框。
    focus: bool,
    error: Option<String>,
}

impl Panel {
    pub fn new() -> Panel {
        Panel { input: String::new(), focus: true, error: None }
    }

    /// 窗口做完 `Action` 后告诉面板结果（出错时显示在输入框下面）。
    pub fn result(&mut self, result: Result<(), String>) {
        self.error = result.err();
    }

    /// `status` 是现在的定位状态，`None` 是还没设过。
    pub fn ui(&mut self, ctx: &egui::Context, vp: Rect, status: Option<&Status>) -> Option<Action> {
        let mut action = None;
        egui::Area::new(Id::new("location-scrim")).fixed_pos(vp.min).order(Order::Middle).show(ctx, |ui| {
            let response = ui.allocate_rect(vp, Sense::click());
            ui.painter().rect_filled(vp, 0.0, SCRIM);
            if response.clicked() {
                action = Some(Action::Close);
            }
        });

        let width = (vp.width() - 32.0).clamp(240.0, 520.0);
        let height = (vp.height() - 32.0).clamp(200.0, 470.0);
        let rect = Rect::from_center_size(vp.center(), vec2(width, height));
        egui::Area::new(Id::new("location-card")).fixed_pos(rect.min).order(Order::Foreground).show(ctx, |ui| {
            ui.painter().rect_filled(rect, CornerRadius::same(RADIUS_LARGE), SURFACE);
            ui.painter().rect_stroke(rect, CornerRadius::same(RADIUS_LARGE), (1.0, LINE), egui::StrokeKind::Inside);
            ui.allocate_rect(rect, Sense::click());
            let inner = rect.shrink(18.0);
            ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                ui.set_width(inner.width());
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    if let Some(a) = self.contents(ui, status) {
                        action = Some(a);
                    }
                });
            });
        });
        action
    }

    fn contents(&mut self, ui: &mut egui::Ui, status: Option<&Status>) -> Option<Action> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new(t!("定位", "Location")).size(17.0).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(theme::quiet(t!("关闭", "Close"))).clicked() {
                    action = Some(Action::Close);
                }
            });
        });
        let now = match status {
            None => t!(
                "还没设过：安卓里的 GPS 报的是系统镜像自带的假位置（美国山景城）",
                "Not set yet: Android's GPS reports the system image's built-in fake location (Mountain View, USA)"
            )
            .to_string(),
            Some(s) => t!(format!("现在：{:.6}, {:.6}", s.lat, s.lon), format!("Now: {:.6}, {:.6}", s.lat, s.lon)),
        };
        ui.label(RichText::new(now).size(13.0).color(TEXT));
        if let Some(s) = status.filter(|s| s.moving) {
            ui.horizontal(|ui| {
                let left = s.remaining_m.map_or_else(
                    || t!("绕圈走", "looping").to_string(),
                    |m| t!(format!("还剩 {m:.0} 米"), format!("{m:.0} m to go")),
                );
                ui.label(
                    RichText::new(t!(
                        format!("正沿路线走，{:.1} 千米每小时，{left}", s.speed_kmh),
                        format!("Walking a route at {:.1} km/h, {left}", s.speed_kmh)
                    ))
                    .size(12.0)
                    .color(MUTED),
                );
                if ui.add(theme::quiet(t!("停下", "Stop"))).clicked() {
                    action = Some(Action::Halt);
                }
            });
        }
        let using = status.and_then(|s| s.asked_secs_ago).is_some_and(|s| s < 3.0);
        let hint = if using {
            t!("安卓里有应用正在用定位，改了马上就到", "An app on Android is using location; changes arrive within a second")
        } else {
            t!(
                "地图、游戏这类应用要位置时拿到的就是这里设的；下次开机接着用",
                "Maps, games and other apps get the location set here; it stays the same after a restart"
            )
        };
        ui.label(RichText::new(hint).size(12.0).color(MUTED));
        ui.add_space(10.0);

        ui.label(RichText::new(t!("纬度, 经度（地图上复制来的就行）", "Latitude, longitude (paste from a map)")).size(12.0).color(MUTED));
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.input)
                    .hint_text("31.2304, 121.4737")
                    .desired_width((ui.available_width() - 90.0).max(120.0)),
            );
            if std::mem::take(&mut self.focus) {
                edit.request_focus();
            }
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.add(theme::primary(t!("设到这里", "Go"), 13.0)).clicked() || enter {
                match location::parse_point(&self.input) {
                    Ok((lat, lon)) => action = Some(Action::Set(lat, lon)),
                    Err(e) => self.error = Some(e),
                }
            }
        });
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).size(12.0).color(DANGER));
        }
        ui.add_space(8.0);

        if status.is_some() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(t!(format!("挪一步（{STEP_M:.0} 米）"), format!("Step ({STEP_M:.0} m)"))).size(12.0).color(MUTED),
                );
                for (label, north, east) in [
                    (t!("北", "N"), STEP_M, 0.0),
                    (t!("南", "S"), -STEP_M, 0.0),
                    (t!("西", "W"), 0.0, -STEP_M),
                    (t!("东", "E"), 0.0, STEP_M),
                ] {
                    if ui.button(label).clicked() {
                        action = Some(Action::Nudge(north, east));
                    }
                }
            });
            ui.add_space(8.0);
        }

        ui.label(RichText::new(t!("常用地点", "Places")).size(12.0).color(MUTED));
        ui.horizontal_wrapped(|ui| {
            for (zh, en, lat, lon) in PLACES {
                if ui.button(t!(zh, en)).clicked() {
                    self.input = format!("{lat}, {lon}");
                    action = Some(Action::Set(lat, lon));
                }
            }
        });
        action
    }
}

/// 从 `(lat, lon)` 往北 `north` 米、往东 `east` 米。
pub fn moved(lat: f64, lon: f64, north: f64, east: f64) -> (f64, f64) {
    const METERS_PER_DEGREE: f64 = 111_195.0;
    let lat2 = (lat + north / METERS_PER_DEGREE).clamp(-90.0, 90.0);
    // 越靠近两极，一度经度越短；极点附近不挪经度。
    let shrink = lat.to_radians().cos();
    let mut lon2 = if shrink > 1e-6 { lon + east / (METERS_PER_DEGREE * shrink) } else { lon };
    if lon2 > 180.0 {
        lon2 -= 360.0;
    } else if lon2 < -180.0 {
        lon2 += 360.0;
    }
    (lat2, lon2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_is_about_the_right_distance_everywhere() {
        for &(lat, lon) in &[(0.0, 0.0), (31.23, 121.47), (-33.86, 151.21), (60.0, 179.9999)] {
            for &(north, east) in &[(STEP_M, 0.0), (0.0, STEP_M), (-STEP_M, 0.0), (0.0, -STEP_M)] {
                let to = moved(lat, lon, north, east);
                let d = location::meters((lat, lon), to);
                assert!((d - STEP_M).abs() < 0.05, "{lat},{lon} {north},{east} → {to:?} 是 {d} 米");
                assert!((-180.0..=180.0).contains(&to.1));
            }
        }
    }

    #[test]
    fn places_are_on_the_earth() {
        for (zh, _, lat, lon) in PLACES {
            assert!(location::Fix::at(lat, lon).check().is_ok(), "{zh}");
        }
    }
}
