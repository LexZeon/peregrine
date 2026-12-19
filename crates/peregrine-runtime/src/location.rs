//! 定位模拟：主机这一头。
//!
//! 镜像里的定位服务（AOSP 的 `android.hardware.gnss-service.example`）不自己算位置。有应用要 GPS 时它每秒
//! 往 `/dev/gnss1`（就是 hvc7，「location」那路控制台）写一句 `CMD_GET_LOCATION`，再读回一行 GnssLogger 格式的
//! `Fix,GPS,纬度,经度,…`，结尾四个换行表示这一份说完了（见 [`fix_line`]）。它把最近读到的那份留着，读不到新的
//! 就接着用旧的；一份也没读到过时报它自己写死的假位置（美国山景城，时间停在 2018 年）。
//!
//! 所以主机这边只要在每次被问时答一份当前位置。没设过位置就不答，安卓里照旧是那个假位置。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 定位服务问位置的那句话。
const ASK: &[u8] = b"CMD_GET_LOCATION";
/// 地球平均半径，米。算两点距离、沿路线走用。
const EARTH_RADIUS: f64 = 6_371_008.8;
/// 默认的移动速度：步行，千米每小时。
pub const DEFAULT_SPEED_KMH: f64 = 5.0;
/// 存在实例目录里的上次位置（下次开机接着用）。
const SAVED: &str = "location.json";

/// 一个位置。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fix {
    /// 纬度，度，北正南负。
    pub lat: f64,
    /// 经度，度，东正西负。
    pub lon: f64,
    /// 海拔，米。
    #[serde(default)]
    pub alt: f64,
    /// 速度，米每秒。
    #[serde(default, skip_serializing)]
    pub speed: f64,
    /// 朝向，度，正北是 0、顺时针。
    #[serde(default, skip_serializing)]
    pub bearing: f64,
}

impl Fix {
    pub fn at(lat: f64, lon: f64) -> Fix {
        Fix { lat, lon, alt: 0.0, speed: 0.0, bearing: 0.0 }
    }

    /// 坐标在地球上（纬度 ±90、经度 ±180 以内）。
    pub fn check(&self) -> Result<(), String> {
        if !(self.lat.is_finite() && (-90.0..=90.0).contains(&self.lat)) {
            return Err(format!("纬度 {} 不对：要在 -90 到 90 之间", self.lat));
        }
        if !(self.lon.is_finite() && (-180.0..=180.0).contains(&self.lon)) {
            return Err(format!("经度 {} 不对：要在 -180 到 180 之间", self.lon));
        }
        if !self.alt.is_finite() {
            return Err("海拔不对".into());
        }
        Ok(())
    }
}

/// 沿着一串点匀速走。
#[derive(Clone, Debug)]
struct Route {
    points: Vec<(f64, f64)>,
    /// 走到第 i 个点时累计走了多少米（第 0 个是 0）。
    distance: Vec<f64>,
    /// 米每秒。
    speed: f64,
    looped: bool,
    alt: f64,
    started: Instant,
}

impl Route {
    fn new(points: Vec<(f64, f64)>, speed_kmh: f64, looped: bool, alt: f64, now: Instant) -> Result<Route, String> {
        if points.len() < 2 {
            return Err("路线至少要两个点".into());
        }
        for &(lat, lon) in &points {
            Fix::at(lat, lon).check()?;
        }
        if !(speed_kmh.is_finite() && speed_kmh > 0.0 && speed_kmh <= 20_000.0) {
            return Err(format!("速度 {speed_kmh} 千米每小时不对：要大于 0、不超过 20000"));
        }
        let mut points = points;
        if looped && points.first() != points.last() {
            // 绕圈：最后一段走回起点。
            points.push(points[0]);
        }
        let mut distance = vec![0.0];
        for pair in points.windows(2) {
            distance.push(distance.last().unwrap() + meters(pair[0], pair[1]));
        }
        if *distance.last().unwrap() < 0.01 {
            return Err("路线上的点都在同一个地方".into());
        }
        Ok(Route { points, distance, speed: speed_kmh / 3.6, looped, alt, started: now })
    }

    fn length(&self) -> f64 {
        *self.distance.last().unwrap()
    }

    /// `now` 时在哪；第二个值表示走完了（不绕圈的路线停在终点）。
    fn position(&self, now: Instant) -> (Fix, bool) {
        let total = self.length();
        let mut gone = now.saturating_duration_since(self.started).as_secs_f64() * self.speed;
        let finished = !self.looped && gone >= total;
        if self.looped {
            gone %= total;
        } else {
            gone = gone.min(total);
        }
        // 落在哪一段上（长度为零的段跳过）。
        let i = self.distance.partition_point(|&d| d <= gone).clamp(1, self.points.len() - 1);
        let (a, b) = (self.points[i - 1], self.points[i]);
        let span = self.distance[i] - self.distance[i - 1];
        let t = if span > 0.0 { ((gone - self.distance[i - 1]) / span).clamp(0.0, 1.0) } else { 1.0 };
        // 一段通常只有几十到几百米，经纬度直接线性插值就够了（误差远小于定位本身的精度）。
        let mut lon_delta = b.1 - a.1;
        if lon_delta > 180.0 {
            lon_delta -= 360.0;
        } else if lon_delta < -180.0 {
            lon_delta += 360.0;
        }
        let mut lon = a.1 + lon_delta * t;
        if lon > 180.0 {
            lon -= 360.0;
        } else if lon < -180.0 {
            lon += 360.0;
        }
        let fix = Fix {
            lat: a.0 + (b.0 - a.0) * t,
            lon,
            alt: self.alt,
            speed: if finished { 0.0 } else { self.speed },
            bearing: bearing(a, b),
        };
        (fix, finished)
    }
}

/// 两点之间的大圆距离，米。
pub fn meters(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (la1, la2) = (a.0.to_radians(), b.0.to_radians());
    let dla = la2 - la1;
    let dlo = (b.1 - a.1).to_radians();
    let h = (dla / 2.0).sin().powi(2) + la1.cos() * la2.cos() * (dlo / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS * h.sqrt().min(1.0).asin()
}

/// 从 a 出发往 b 走的朝向，度，正北 0、顺时针。
pub fn bearing(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (la1, la2) = (a.0.to_radians(), b.0.to_radians());
    let dlo = (b.1 - a.1).to_radians();
    let y = dlo.sin() * la2.cos();
    let x = la1.cos() * la2.sin() - la1.sin() * la2.cos() * dlo.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

enum Source {
    /// 没设过：不答，安卓里是定位服务自己的假位置。
    None,
    Fixed(Fix),
    Route(Route),
}

struct State {
    source: Source,
    /// 定位服务一共问过几次、最后一次是什么时候（有应用在用 GPS 时每秒一次）。
    asks: u64,
    last_ask: Option<Instant>,
    /// 位置存到哪（实例目录里的 location.json）；测试里不存。
    save_to: Option<PathBuf>,
}

/// 现在的定位状态，给 `info` 和命令行看。
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub lat: f64,
    pub lon: f64,
    pub alt: f64,
    /// 千米每小时。
    pub speed_kmh: f64,
    pub bearing: f64,
    /// 正沿着路线走。
    pub moving: bool,
    /// 路线剩下多少米（没在走时没有）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_m: Option<f64>,
    /// 定位服务上次来问是几秒前（没问过时没有）：一两秒以内说明安卓里有应用正在用 GPS。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_secs_ago: Option<f64>,
}

/// 定位模拟的句柄：控制通道、播放器拿着它改位置。
#[derive(Clone)]
pub struct Gnss(Arc<Mutex<State>>);

impl Gnss {
    /// `instance_dir` 里有上次的位置就接着用，之后的改动也存在那里。
    pub fn new(instance_dir: Option<&Path>) -> Gnss {
        let save_to = instance_dir.map(|d| d.join(SAVED));
        let source = match save_to.as_deref().map(load) {
            Some(Some(fix)) => Source::Fixed(fix),
            _ => Source::None,
        };
        Gnss(Arc::new(Mutex::new(State { source, asks: 0, last_ask: None, save_to })))
    }

    /// 停在一个位置。
    pub fn set(&self, mut fix: Fix) -> Result<Status, String> {
        fix.check()?;
        fix.speed = 0.0;
        fix.bearing = 0.0;
        let mut s = self.0.lock().unwrap();
        s.source = Source::Fixed(fix);
        save(&s.save_to, fix);
        Ok(status(&mut s, Instant::now()).expect("刚设了位置"))
    }

    /// 从第一个点开始，按 `speed_kmh` 沿着这串点走；`looped` 时走回起点再接着绕。
    pub fn walk(&self, points: Vec<(f64, f64)>, speed_kmh: f64, looped: bool, alt: f64) -> Result<Status, String> {
        let now = Instant::now();
        let route = Route::new(points, speed_kmh, looped, alt, now)?;
        let mut s = self.0.lock().unwrap();
        s.source = Source::Route(route);
        Ok(status(&mut s, now).expect("刚设了路线"))
    }

    /// 停在现在走到的地方（没在走时什么也不做）。
    pub fn halt(&self) -> Option<Status> {
        let mut s = self.0.lock().unwrap();
        let now = Instant::now();
        if let Source::Route(route) = &s.source {
            let mut fix = route.position(now).0;
            fix.speed = 0.0;
            s.source = Source::Fixed(fix);
            save(&s.save_to, fix);
        }
        status(&mut s, now)
    }

    /// 现在的状态；没设过位置时是 `None`。
    pub fn status(&self) -> Option<Status> {
        status(&mut self.0.lock().unwrap(), Instant::now())
    }

    /// 定位服务来问了：要答的那一行（没设过位置时不答）。
    fn answer(&self, now: Instant, wall: SystemTime) -> Option<String> {
        let mut s = self.0.lock().unwrap();
        s.asks += 1;
        s.last_ask = Some(now);
        let fix = current(&mut s, now)?;
        Some(fix_line(&fix, wall))
    }
}

/// 现在的位置；沿路线走完了就停在终点并存下来。
fn current(s: &mut State, now: Instant) -> Option<Fix> {
    match &s.source {
        Source::None => None,
        Source::Fixed(fix) => Some(*fix),
        Source::Route(route) => {
            let (fix, finished) = route.position(now);
            if finished {
                s.source = Source::Fixed(fix);
                save(&s.save_to, fix);
            }
            Some(fix)
        }
    }
}

fn status(s: &mut State, now: Instant) -> Option<Status> {
    let fix = current(s, now)?;
    let remaining_m = match &s.source {
        Source::Route(route) if !route.looped => {
            let gone = now.saturating_duration_since(route.started).as_secs_f64() * route.speed;
            Some((route.length() - gone).max(0.0))
        }
        _ => None,
    };
    Some(Status {
        lat: fix.lat,
        lon: fix.lon,
        alt: fix.alt,
        speed_kmh: fix.speed * 3.6,
        bearing: fix.bearing,
        moving: matches!(s.source, Source::Route(_)),
        remaining_m,
        asked_secs_ago: s.last_ask.map(|t| now.saturating_duration_since(t).as_secs_f64()),
    })
}

fn load(path: &Path) -> Option<Fix> {
    let fix: Fix = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    fix.check().ok()?;
    Some(fix)
}

fn save(path: &Option<PathBuf>, fix: Fix) {
    let Some(path) = path else { return };
    let text = serde_json::to_string(&Fix { speed: 0.0, bearing: 0.0, ..fix }).expect("位置能写成 JSON");
    if let Err(e) = std::fs::write(path, text) {
        log::warn!("存位置到 {} 失败：{e}", path.display());
    }
}

/// 一份答复：GnssLogger 的「Fix」行，定位服务按逗号切开、每一列都用 stod / stof / stoll 解析
/// （解析不了就抛异常，整个定位服务崩掉重启，所以每一列都必须是合法的数）。列依次是：
/// Fix, Provider, LatitudeDegrees, LongitudeDegrees, AltitudeMeters, SpeedMps, AccuracyMeters, BearingDegrees,
/// UnixTimeMillis, SpeedAccuracyMps, BearingAccuracyDegrees, elapsedRealtimeNanos,
/// VerticalAccuracyMeters, MockLocation, NumberOfUsedSignals, VerticalSpeedAccuracyMps, SolutionType。
/// 结尾四个换行表示这一份说完了。
fn fix_line(fix: &Fix, wall: SystemTime) -> String {
    let millis = wall.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    format!(
        "Fix,GPS,{:.7},{:.7},{:.2},{:.3},{ACCURACY:.1},{:.2},{millis},0.5,5.0,0,{ACCURACY:.1},0,12,0.5,0\n\n\n\n",
        fix.lat, fix.lon, fix.alt, fix.speed, fix.bearing
    )
}

/// 报给安卓的水平、垂直精度，米（真手机在室外开阔处大约这么准）。
const ACCURACY: f64 = 3.0;

/// 启动应答线程：`from_guest` 是 hvc7 上定位服务写来的字节，`reply` 往 hvc7 里送答复。
/// 控制台设备（也就是虚拟机）销毁后 `from_guest` 断开，线程随之退出。
pub fn spawn(gnss: Gnss, from_guest: Receiver<Vec<u8>>, reply: impl Fn(&[u8]) + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new().name("gnss".into()).spawn(move || {
        let mut pending = Vec::new();
        while let Ok(bytes) = from_guest.recv() {
            pending.extend_from_slice(&bytes);
            let mut asked = false;
            while let Some(at) = find(&pending, ASK) {
                pending.drain(..at + ASK.len());
                asked = true;
            }
            // 留一截尾巴：一句话可能被拆在两次写里。
            if pending.len() > ASK.len() {
                pending.drain(..pending.len() - ASK.len());
            }
            if asked {
                if let Some(text) = gnss.answer(Instant::now(), SystemTime::now()) {
                    reply(text.as_bytes());
                }
            }
        }
    })?;
    Ok(())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 解析 `纬度,经度`（地图上复制来的那种，逗号后可以有空格，也可以用空格分开）。
pub fn parse_point(text: &str) -> Result<(f64, f64), String> {
    let parts: Vec<&str> = text.split(|c: char| c == ',' || c == '，' || c.is_whitespace()).filter(|p| !p.is_empty()).collect();
    let [lat, lon] = parts[..] else {
        return Err(format!("「{text}」不是「纬度,经度」"));
    };
    let lat: f64 = lat.parse().map_err(|_| format!("「{lat}」不是数字"))?;
    let lon: f64 = lon.parse().map_err(|_| format!("「{lon}」不是数字"))?;
    Fix::at(lat, lon).check()?;
    Ok((lat, lon))
}

/// 从 GPX 文件里取路线：轨迹点（trkpt）、路线点（rtept），都没有时用航点（wpt），按出现的顺序。
pub fn parse_gpx(text: &str) -> Result<Vec<(f64, f64)>, String> {
    let collect = |tag: &str| -> Result<Vec<(f64, f64)>, String> {
        let open = format!("<{tag}");
        let mut points = Vec::new();
        let mut rest = text;
        while let Some(at) = rest.find(&open) {
            rest = &rest[at + open.len()..];
            // 标签名后面必须是空白（别把 <trkpts 之类当成 <trkpt）。
            if !rest.starts_with(|c: char| c.is_whitespace()) {
                continue;
            }
            let end = rest.find('>').ok_or("GPX 文件不完整")?;
            let attrs = &rest[..end];
            let lat = attr(attrs, "lat").ok_or_else(|| format!("<{tag}> 没有 lat"))?;
            let lon = attr(attrs, "lon").ok_or_else(|| format!("<{tag}> 没有 lon"))?;
            let point = (lat.parse().map_err(|_| format!("纬度「{lat}」不是数字"))?, lon.parse().map_err(|_| format!("经度「{lon}」不是数字"))?);
            Fix::at(point.0, point.1).check()?;
            points.push(point);
        }
        Ok(points)
    };
    let mut points = collect("trkpt")?;
    if points.is_empty() {
        points = collect("rtept")?;
    }
    if points.is_empty() {
        points = collect("wpt")?;
    }
    if points.is_empty() {
        return Err("GPX 文件里没有轨迹点、路线点或航点".into());
    }
    Ok(points)
}

/// 标签里 `name="值"` 或 `name='值'` 的值。
fn attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = attrs;
    loop {
        let at = rest.find(name)?;
        let before = rest[..at].chars().next_back();
        let after = rest[at + name.len()..].trim_start();
        rest = &rest[at + name.len()..];
        if before.is_some_and(|c| !c.is_whitespace()) {
            continue;
        }
        let Some(after) = after.strip_prefix('=') else { continue };
        let after = after.trim_start();
        let quote = after.chars().next()?;
        if quote != '"' && quote != '\'' {
            continue;
        }
        let value = &after[1..];
        return Some(&value[..value.find(quote)?]);
    }
}

/// 一段路线按 `speed_kmh` 走完要多久。
pub fn duration(points: &[(f64, f64)], speed_kmh: f64) -> Duration {
    let length: f64 = points.windows(2).map(|p| meters(p[0], p[1])).sum();
    Duration::from_secs_f64(length / (speed_kmh / 3.6))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-18 13:45:30.250 UTC。
    fn wall() -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_797_601_530_250)
    }

    #[test]
    fn answers_with_a_fix_line_every_column_of_which_is_a_number() {
        let fix = Fix { lat: 31.2304, lon: -121.4737, alt: 12.5, speed: 1.4, bearing: 90.0 };
        let text = fix_line(&fix, wall());
        let line = text.strip_suffix("\n\n\n\n").expect("四个换行结尾");
        assert!(!line.contains('\n'));
        let columns: Vec<&str> = line.split(',').collect();
        // 定位服务要至少 12 列，从第 3 列起每列都要能当数解析，否则它会崩。
        assert!(columns.len() >= 12, "{line}");
        assert_eq!((columns[0], columns[1]), ("Fix", "GPS"));
        for c in &columns[2..] {
            assert!(c.parse::<f64>().is_ok(), "「{c}」不是数：{line}");
        }
        assert_eq!(columns[2].parse::<f64>().unwrap(), 31.2304);
        assert_eq!(columns[3].parse::<f64>().unwrap(), -121.4737);
        assert_eq!(columns[4].parse::<f64>().unwrap(), 12.5);
        assert_eq!(columns[5].parse::<f64>().unwrap(), 1.4);
        assert_eq!(columns[7].parse::<f64>().unwrap(), 90.0);
        assert_eq!(columns[8], "1797601530250");
    }

    #[test]
    fn distance_and_bearing() {
        // 赤道上经度差 1 度约 111.2 千米，朝东。
        let d = meters((0.0, 0.0), (0.0, 1.0));
        assert!((d - 111_195.0).abs() < 50.0, "{d}");
        assert!((bearing((0.0, 0.0), (0.0, 1.0)) - 90.0).abs() < 1e-9);
        assert!((bearing((0.0, 0.0), (1.0, 0.0)) - 0.0).abs() < 1e-9);
        assert!((bearing((0.0, 0.0), (0.0, -1.0)) - 270.0).abs() < 1e-9);
    }

    #[test]
    fn walks_along_the_route_and_stops_at_the_end() {
        let t0 = Instant::now();
        // 朝东 1 度（约 111 千米）再朝北 1 度；3600 千米每小时，也就是每秒 1 千米。
        let route = Route::new(vec![(0.0, 0.0), (0.0, 1.0), (1.0, 1.0)], 3600.0, false, 7.0, t0).unwrap();
        let (fix, done) = route.position(t0);
        assert_eq!((fix.lat, fix.lon, done), (0.0, 0.0, false));
        let (fix, _) = route.position(t0 + Duration::from_secs_f64(111.195 / 2.0));
        assert!((fix.lon - 0.5).abs() < 1e-3 && fix.lat.abs() < 1e-9, "{fix:?}");
        assert!((fix.bearing - 90.0).abs() < 1e-6);
        assert!((fix.speed - 1000.0).abs() < 1e-9);
        assert_eq!(fix.alt, 7.0);
        let (fix, _) = route.position(t0 + Duration::from_secs_f64(111.195 * 1.5));
        assert!((fix.lat - 0.5).abs() < 1e-3 && (fix.lon - 1.0).abs() < 1e-9, "{fix:?}");
        assert!(fix.bearing.abs() < 1e-6);
        let (fix, done) = route.position(t0 + Duration::from_secs(1000));
        assert!(done);
        assert_eq!((fix.lat, fix.lon, fix.speed), (1.0, 1.0, 0.0));
    }

    #[test]
    fn a_looped_route_comes_back_to_the_start() {
        let t0 = Instant::now();
        let route = Route::new(vec![(0.0, 0.0), (0.0, 0.01)], 3.6, true, 0.0, t0).unwrap();
        // 一圈是来回两段，约 2224 米，1 米每秒。
        let lap = route.length();
        assert!((lap - 2223.9).abs() < 1.0, "{lap}");
        let (fix, done) = route.position(t0 + Duration::from_secs_f64(lap * 0.75));
        assert!(!done);
        assert!((fix.lon - 0.005).abs() < 1e-5, "{fix:?}");
        assert!((fix.bearing - 270.0).abs() < 1e-6);
        let (fix, _) = route.position(t0 + Duration::from_secs_f64(lap * 3.25));
        assert!((fix.lon - 0.005).abs() < 1e-5 && (fix.bearing - 90.0).abs() < 1e-6, "{fix:?}");
    }

    #[test]
    fn crossing_the_date_line_takes_the_short_way() {
        let t0 = Instant::now();
        let route = Route::new(vec![(0.0, 179.9), (0.0, -179.9)], 3.6, false, 0.0, t0).unwrap();
        assert!(route.length() < 25_000.0, "{}", route.length());
        let (fix, _) = route.position(t0 + Duration::from_secs_f64(route.length() / 2.0));
        assert!(fix.lon.abs() > 179.99, "{fix:?}");
    }

    #[test]
    fn rejects_bad_input() {
        assert!(Fix::at(91.0, 0.0).check().is_err());
        assert!(Fix::at(0.0, -180.5).check().is_err());
        assert!(Fix::at(f64::NAN, 0.0).check().is_err());
        let t0 = Instant::now();
        assert!(Route::new(vec![(0.0, 0.0)], 5.0, false, 0.0, t0).is_err());
        assert!(Route::new(vec![(1.0, 1.0), (1.0, 1.0)], 5.0, false, 0.0, t0).is_err());
        assert!(Route::new(vec![(0.0, 0.0), (0.0, 1.0)], 0.0, false, 0.0, t0).is_err());
    }

    #[test]
    fn parses_points_people_paste() {
        assert_eq!(parse_point("31.2304, 121.4737").unwrap(), (31.2304, 121.4737));
        assert_eq!(parse_point("31.2304，121.4737").unwrap(), (31.2304, 121.4737));
        assert_eq!(parse_point(" -33.86 151.21 ").unwrap(), (-33.86, 151.21));
        assert!(parse_point("31.2304").is_err());
        assert!(parse_point("abc,1").is_err());
        assert!(parse_point("100,1").is_err());
    }

    #[test]
    fn parses_gpx_tracks_routes_and_waypoints() {
        let track = r#"<?xml version="1.0"?><gpx><trk><trkseg>
            <trkpt lat="31.1" lon="121.1"><ele>3</ele></trkpt>
            <trkpt lon='121.2' lat='31.2'/>
        </trkseg></trk><wpt lat="1" lon="1"/></gpx>"#;
        assert_eq!(parse_gpx(track).unwrap(), vec![(31.1, 121.1), (31.2, 121.2)]);
        let route = r#"<gpx><rte><rtept lat="1.5" lon="2.5"/><rtept lat="1.6" lon="2.6"/></rte></gpx>"#;
        assert_eq!(parse_gpx(route).unwrap(), vec![(1.5, 2.5), (1.6, 2.6)]);
        let waypoints = r#"<gpx><wpt lat="-1" lon="-2"><name>a</name></wpt></gpx>"#;
        assert_eq!(parse_gpx(waypoints).unwrap(), vec![(-1.0, -2.0)]);
        assert!(parse_gpx("<gpx></gpx>").is_err());
        assert!(parse_gpx(r#"<gpx><trkpt lat="x" lon="1"/></gpx>"#).is_err());
        // 属性名是别的名字的一部分时不算（metalat 不是 lat）。
        assert_eq!(attr(r#" metalat="9" lat="1""#, "lat"), Some("1"));
    }

    #[test]
    fn the_responder_answers_each_ask_and_stays_quiet_until_a_position_is_set() {
        let gnss = Gnss::new(None);
        let (to_responder, from_guest) = std::sync::mpsc::channel();
        let (replies, received) = std::sync::mpsc::channel::<String>();
        spawn(gnss.clone(), from_guest, move |b| replies.send(String::from_utf8(b.to_vec()).unwrap()).unwrap()).unwrap();

        to_responder.send(ASK.to_vec()).unwrap();
        assert!(received.recv_timeout(Duration::from_millis(200)).is_err(), "没设位置时不答");

        gnss.set(Fix::at(31.2304, 121.4737)).unwrap();
        // 一句话拆成两次写进来也认得。
        to_responder.send(b"CMD_GET_LOC".to_vec()).unwrap();
        to_responder.send(b"ATION".to_vec()).unwrap();
        let text = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(text.starts_with("Fix,GPS,31.2304000,121.4737000,"), "{text}");
        let status = gnss.status().unwrap();
        assert!(status.asked_secs_ago.unwrap() < 2.0);
        assert!(!status.moving);
    }

    #[test]
    fn the_position_survives_a_restart_but_a_route_only_its_end() {
        let dir = std::env::temp_dir().join(format!("peregrine-location-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gnss = Gnss::new(Some(&dir));
        assert!(gnss.status().is_none());
        gnss.set(Fix { alt: 4.0, ..Fix::at(48.8584, 2.2945) }).unwrap();
        let again = Gnss::new(Some(&dir)).status().unwrap();
        assert_eq!((again.lat, again.lon, again.alt), (48.8584, 2.2945, 4.0));

        // 走到一半停下：存的是停下的地方。
        gnss.walk(vec![(0.0, 0.0), (0.0, 1.0)], 3600.0, false, 0.0).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let halted = gnss.halt().unwrap();
        assert!(!halted.moving && halted.lon > 0.0 && halted.lon < 0.01, "{halted:?}");
        let again = Gnss::new(Some(&dir)).status().unwrap();
        // 经过 JSON 来回一趟，最后一位可能差一点（1e-9 度不到 1 毫米）。
        assert!((again.lat - halted.lat).abs() < 1e-9 && (again.lon - halted.lon).abs() < 1e-9, "{again:?} {halted:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
