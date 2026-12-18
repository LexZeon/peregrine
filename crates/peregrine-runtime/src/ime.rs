//! 「用电脑的输入法」：安卓里装一个没有界面的输入法（源码在 `tools/peregrine-ime`），电脑上的输入法
//! 打出来的字经 adb 直接交给它。电脑上装了什么输入法（中文、日文、韩文……），安卓里就能打什么字，
//! 不用在安卓里另装输入法。
//!
//! 它反过来告诉主机：输入框什么时候得到、失去焦点（播放器据此打开电脑的输入法、暂停键位映射，
//! 免得在聊天框里打 W 时角色往前走），光标在屏幕上哪里（电脑输入法的候选窗放在它旁边）。
//!
//! 剪贴板也走它：安卓 10 起只有默认输入法能在后台读剪贴板。安卓里复制了文字它报上来，主机也能把文字放进安卓的剪贴板。
//! 消息格式见 `PeregrineIme.java` 开头。

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use peregrine_adb::{Adb, AdbWriter};

pub const PACKAGE: &str = "io.github.lexzeon.peregrine.ime";
pub const ID: &str = "io.github.lexzeon.peregrine.ime/.PeregrineIme";
const SERVICE: &str = "localabstract:peregrine_ime";
/// 装好以后记下装的是哪一版（安装包内容的哈希）；下次开机对得上就不用再装。
#[cfg(target_arch = "aarch64")]
const STAMP: &str = "/data/local/tmp/peregrine-ime.stamp";
/// 连不上安卓里的输入法时隔多久再试（开机头几秒它还没起来；用户也可能换成了别的输入法）。
const RETRY: Duration = Duration::from_secs(2);
/// 安卓发来的单条消息不会这么大，超过就是流乱了。剪贴板的文字安卓那边截到这以内。
const MAX_EVENT: usize = 1 << 20;
/// 往安卓的剪贴板里放文字最多这么多字节（输入法那边一条消息最多 1 MiB）。
pub const MAX_CLIP: usize = (1 << 20) - 16;

/// 开机整备时装进安卓的安装包（`tools/peregrine-ime/build.sh` 构建）。
#[cfg(target_arch = "aarch64")]
static APK: &[u8] = include_bytes!("../assets/peregrine-ime.apk");

/// 安卓里的输入法报来的事。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// 有输入框得到（`true`）或失去（`false`）焦点。和输入法断开时也报 `false`。
    Editing(bool),
    /// 光标在安卓屏幕上的位置（像素）：横坐标、上沿、下沿。
    Cursor { x: i32, top: i32, bottom: i32 },
    /// 安卓的剪贴板里现在是这段文字（安卓里有人复制了文字）。主机自己放进去的不会再报回来。
    Clipboard(String),
    /// 屏幕转了几个 90°（0 到 3，同安卓的 `Surface.ROTATION_*`）。连上时报一次，转了再报。
    /// 安卓转屏时把画面侧着画进同一块屏，主机要把它转正。
    Rotation(u8),
}

/// 开机整备时调用：没装、或者装的不是这一版就装上。第一次装上时设成默认输入法；
/// 之后用户在安卓设置里换成别的输入法，就不再替他换回来。
#[cfg(target_arch = "aarch64")]
pub(crate) fn ensure(adb: &Adb) -> Result<(), String> {
    let stamp = format!("{:016x}", fnv1a(APK));
    let state = adb
        .shell(&format!(
            "pm path {PACKAGE} >/dev/null 2>&1 && echo installed; \
             echo \"current=$(settings get secure default_input_method)\"; cat {STAMP} 2>/dev/null"
        ))
        .map_err(|e| e.to_string())?
        .stdout_text();
    let installed = state.lines().any(|line| line.trim() == "installed");
    if installed && state.lines().any(|line| line.trim() == stamp) {
        return Ok(());
    }
    let was_default = state.lines().any(|line| line.trim() == format!("current={ID}"));
    let install = |adb: &Adb| adb.install(&mut &APK[..], APK.len() as u64, &["-r", "-t"]);
    let mut select = !installed;
    if let Err(e) = install(adb) {
        if !installed {
            return Err(e.to_string());
        }
        // 每次构建用的签名钥匙不一样，覆盖安装会因为签名对不上失败：先卸掉再装（输入法没有要留的数据）。
        adb.shell(&format!("pm uninstall {PACKAGE}")).map_err(|e| e.to_string())?;
        install(adb).map_err(|e| e.to_string())?;
        select = was_default;
    }
    // 刚装上的输入法要等系统的输入法服务处理完安装广播才认得，马上 enable 会报「Unknown input method」
    // （全新实例第一次开机、电脑忙的时候实测碰到过）：先等它出现在列表里，最多 10 秒。
    let mut script = format!(
        "for i in $(seq 50); do ime list -a -s | grep -qx {ID} && break; sleep 0.2; done; ime enable {ID} >/dev/null"
    );
    if select {
        script.push_str(&format!(" && ime set {ID} >/dev/null"));
    }
    script.push_str(&format!(" && echo {stamp} > {STAMP}"));
    let output = adb.shell(&script).map_err(|e| e.to_string())?;
    if output.exit_code.is_some_and(|code| code != 0) {
        return Err(format!("{}{}", output.stdout_text().trim(), String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(())
}

/// 和安卓里输入法的一条长连接（播放器用）。断了会在后台自己重连。
pub struct Link {
    writer: Mutex<Option<AdbWriter>>,
}

impl Link {
    /// 把文字交给当前的输入框；有正在拼写的文字时替换掉它。没连上时返回 `false`。
    pub fn commit(&self, text: &str) -> bool {
        self.send(b'C', text)
    }

    /// 正在拼写、还没选定的文字，先显示在输入框里；空字符串表示清掉。
    pub fn compose(&self, text: &str) -> bool {
        self.send(b'P', text)
    }

    /// 把安卓的剪贴板设成这段文字（太长的截到 [`MAX_CLIP`]）。没连上时返回 `false`。
    pub fn set_clipboard(&self, text: &str) -> bool {
        self.send(b'K', clip(text))
    }

    fn send(&self, kind: u8, text: &str) -> bool {
        let mut writer = self.writer.lock().unwrap();
        let Some(stream) = writer.as_mut() else { return false };
        if stream.write_all(&frame(kind, text.as_bytes())).is_err() {
            *writer = None;
            return false;
        }
        true
    }
}

/// 在后台连上安卓里的输入法，把它报来的事交给 `on_event`（在后台线程里调用）。
/// 返回的 [`Link`] 用来往输入框里送字；它被丢弃后，后台线程在下一次重连时退出。
pub fn watch(addr: SocketAddr, mut on_event: impl FnMut(Event) + Send + 'static) -> Arc<Link> {
    let link = Arc::new(Link { writer: Mutex::new(None) });
    let weak = Arc::downgrade(&link);
    let spawned = std::thread::Builder::new().name("ime-link".into()).spawn(move || {
        while let Some(link) = weak.upgrade() {
            // 流要比 adb 连接先丢：连接一丢套接字就关了。
            let connected = Adb::connect_tcp(addr, Duration::from_secs(2)).ok().and_then(|adb| {
                let stream = adb.open(SERVICE).ok()?;
                Some((adb, stream))
            });
            if let Some((_adb, mut stream)) = connected {
                *link.writer.lock().unwrap() = Some(stream.writer());
                drop(link);
                log::debug!("连上了安卓里的 Peregrine 输入法");
                let _ = read_events(&mut stream, &mut on_event);
                if let Some(link) = weak.upgrade() {
                    *link.writer.lock().unwrap() = None;
                }
                on_event(Event::Editing(false));
            } else {
                drop(link);
            }
            std::thread::sleep(RETRY);
        }
    });
    if let Err(e) = spawned {
        log::warn!("没能启动输入法连接线程：{e}");
    }
    link
}

/// [`type_text`] 为什么没打成。
#[derive(Debug)]
pub enum TypeError {
    /// 安卓里现在用的不是 Peregrine 输入法（用户换成了别的，或者还没装好）。
    NotActive,
    /// 没有输入框有焦点。
    NoFocus,
    Io(io::Error),
}

impl std::fmt::Display for TypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeError::NotActive => f.write_str(
                "安卓里现在用的不是「用电脑的输入法（Peregrine）」：在安卓的「设置 → 系统 → 键盘」里选回它，或者重新启动这台安卓",
            ),
            TypeError::NoFocus => f.write_str("现在没有输入框有焦点：先点一下要打字的输入框"),
            TypeError::Io(e) => write!(f, "和安卓里的输入法通信失败：{e}"),
        }
    }
}

impl std::error::Error for TypeError {}

/// 往当前有焦点的输入框里打一段字，任何语言都行（命令行和 MCP 用）。
pub fn type_text(adb: &Adb, text: &str) -> Result<(), TypeError> {
    let mut stream = adb.open(SERVICE).map_err(|_| TypeError::NotActive)?;
    // 一连上它就先报焦点：没有输入框时直接说，不要让字悄悄丢掉。
    let mut first = None;
    read_one(&mut stream, &mut |event| first = Some(event)).map_err(TypeError::Io)?;
    if first != Some(Event::Editing(true)) {
        return Err(TypeError::NoFocus);
    }
    stream.write_all(&frame(b'C', text.as_bytes())).and_then(|()| stream.flush()).map_err(TypeError::Io)
}

/// 读安卓剪贴板里的文字（命令行和 MCP 用）。剪贴板空着、或者里面不是文字时是空字符串。
pub fn clipboard(adb: &Adb) -> Result<String, TypeError> {
    let mut stream = adb.open(SERVICE).map_err(|_| TypeError::NotActive)?;
    stream.write_all(&frame(b'k', b"")).and_then(|()| stream.flush()).map_err(TypeError::Io)?;
    loop {
        let mut answer = None;
        read_one(&mut stream, &mut |event| {
            if let Event::Clipboard(text) = event {
                answer = Some(text);
            }
        })
        .map_err(TypeError::Io)?;
        if let Some(text) = answer {
            return Ok(text);
        }
    }
}

/// 把安卓的剪贴板设成这段文字（命令行和 MCP 用）。
pub fn set_clipboard(adb: &Adb, text: &str) -> Result<(), TypeError> {
    let mut stream = adb.open(SERVICE).map_err(|_| TypeError::NotActive)?;
    stream.write_all(&frame(b'K', clip(text).as_bytes())).map_err(TypeError::Io)?;
    // 再问一次、等到回答：输入法按顺序处理，回答到了说明前面那条已经设好了（直接断开的话那条可能还没处理）。
    stream.write_all(&frame(b'k', b"")).and_then(|()| stream.flush()).map_err(TypeError::Io)?;
    loop {
        let mut done = false;
        read_one(&mut stream, &mut |event| done |= matches!(event, Event::Clipboard(_))).map_err(TypeError::Io)?;
        if done {
            return Ok(());
        }
    }
}

/// 截到 [`MAX_CLIP`] 字节以内，不切断一个字。
pub fn clip(text: &str) -> &str {
    if text.len() <= MAX_CLIP {
        return text;
    }
    let mut end = MAX_CLIP;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_events(stream: &mut impl Read, on_event: &mut impl FnMut(Event)) -> io::Result<()> {
    loop {
        read_one(stream, on_event)?;
    }
}

/// 读一条消息；认得的交给 `on_event`，不认得的跳过（以后的版本可能多报几种）。
fn read_one(stream: &mut impl Read, on_event: &mut impl FnMut(Event)) -> io::Result<()> {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head)?;
    let length = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if length > MAX_EVENT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "输入法发来的消息太长"));
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    if let Some(event) = parse(head[0], &body) {
        on_event(event);
    }
    Ok(())
}

fn parse(kind: u8, body: &[u8]) -> Option<Event> {
    let int = |at: usize| Some(i32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?));
    match kind {
        b'F' => Some(Event::Editing(*body.first()? != 0)),
        b'R' => Some(Event::Cursor { x: int(0)?, top: int(4)?, bottom: int(8)? }),
        b'K' => Some(Event::Clipboard(String::from_utf8_lossy(body).into_owned())),
        b'O' => Some(Event::Rotation(*body.first()? & 3)),
        _ => None,
    }
}

#[cfg(target_arch = "aarch64")]
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_unknown_messages_are_skipped() {
        let mut bytes = frame(b'F', &[1, 0, 0, 0, 1]);
        bytes.extend(frame(b'X', b"from a newer version"));
        let mut cursor = Vec::new();
        for v in [120i32, 300, 352] {
            cursor.extend_from_slice(&v.to_be_bytes());
        }
        bytes.extend(frame(b'R', &cursor));
        let mut events = Vec::new();
        let result = read_events(&mut &bytes[..], &mut |e| events.push(e));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(events, [Event::Editing(true), Event::Cursor { x: 120, top: 300, bottom: 352 }]);
    }

    #[test]
    fn clipboard_text_comes_through_and_long_text_is_cut_between_characters() {
        let bytes = frame(b'K', "复制的文字".as_bytes());
        let mut events = Vec::new();
        let _ = read_events(&mut &bytes[..], &mut |e| events.push(e));
        assert_eq!(events, [Event::Clipboard("复制的文字".into())]);
        let long = "字".repeat(MAX_CLIP / 3 + 10);
        let cut = clip(&long);
        assert!(cut.len() <= MAX_CLIP && cut.len() > MAX_CLIP - 3);
        assert!(cut.chars().all(|c| c == '字'));
        assert_eq!(clip("短"), "短");
    }

    #[test]
    fn text_is_sent_as_utf8_with_its_byte_length() {
        assert_eq!(frame(b'C', "中文".as_bytes()), [b'C', 0, 0, 0, 6, 0xe4, 0xb8, 0xad, 0xe6, 0x96, 0x87]);
    }

    #[test]
    fn short_or_oversized_messages_are_rejected() {
        assert_eq!(parse(b'R', &[0; 8]), None);
        assert_eq!(parse(b'F', &[]), None);
        let mut huge = vec![b'F'];
        huge.extend_from_slice(&(MAX_EVENT as u32 + 1).to_be_bytes());
        assert!(read_one(&mut &huge[..], &mut |_| {}).is_err());
    }

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn the_bundled_apk_is_a_zip() {
        assert!(APK.starts_with(b"PK\x03\x04") && APK.len() > 1000);
    }
}
