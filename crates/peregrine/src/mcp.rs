//! `peregrine mcp`：把一台安卓以 MCP（Model Context Protocol）服务的形式交给 AI agent。
//!
//! 走标准输入输出，一行一条 JSON-RPC 2.0 消息。agent 那边的配置只要一条命令：
//! `peregrine mcp`（要操作默认那台以外的安卓时加 `--instance <目录>`）。
//!
//! 这里不做任何事情的第二套实现：截图、触摸、按键走控制通道，shell、安装、传文件走 adb，
//! 和命令行的同名命令是同一条路。

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use peregrine_runtime::control::{Key, KeyAction, Request};
use serde_json::{json, Value};

use crate::ctl::{self, Target};

/// 我们会说的协议版本，新的在前。客户端要的版本在这里面就用它的，否则用最新的。
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "操作一台 Peregrine 安卓模拟器。先调 status 看它是否在运行，没在运行就调 start。\
看屏幕用 screenshot，坐标都是屏幕像素（左上角是 0,0），和截图里的像素一一对应。\
点击、滑动、按键之后画面要一点时间才变，再截图确认结果。\
能用 shell 直接办到的事（查包名、启动应用、读系统属性）比点界面快也更可靠。";

/// 工具表：名字、说明、参数的 JSON Schema。
fn tools() -> Value {
    let no_args = json!({ "type": "object", "properties": {} });
    let int = |description: &str| json!({ "type": "integer", "minimum": 0, "description": description });
    json!([
        { "name": "status", "description": "这台安卓是否在运行；在运行的话给出屏幕大小和 adb 地址。", "inputSchema": no_args },
        { "name": "start", "description": "启动这台安卓并等它开机完成（通常几秒）。已经在运行时什么也不做。需要先用 peregrine image fetch 下载过系统镜像。",
          "inputSchema": { "type": "object", "properties": { "wait_s": int("最多等多少秒，默认 120") } } },
        { "name": "stop", "description": "停掉这台安卓（先让它把数据写到磁盘，再断电）。", "inputSchema": no_args },
        { "name": "screenshot", "description": "当前画面（PNG）。直接读显存，约 20 毫秒，可以放心多调。", "inputSchema": no_args },
        { "name": "tap", "description": "点一下屏幕上的一点。",
          "inputSchema": { "type": "object", "required": ["x", "y"], "properties": {
              "x": int("横坐标，像素"), "y": int("纵坐标，像素"), "hold_ms": int("按住多少毫秒，默认 60；长按用 600 以上") } } },
        { "name": "swipe", "description": "从一点滑到另一点（滚动列表、翻页、拖动）。",
          "inputSchema": { "type": "object", "required": ["x1", "y1", "x2", "y2"], "properties": {
              "x1": int("起点横坐标"), "y1": int("起点纵坐标"), "x2": int("终点横坐标"), "y2": int("终点纵坐标"),
              "duration_ms": int("全程多少毫秒，默认 300；越短甩得越远") } } },
        { "name": "key", "description": "按一个键：home、back、menu、power、volume_up、volume_down、app_switch、enter，或 Linux 按键编码（数字）。",
          "inputSchema": { "type": "object", "required": ["key"], "properties": { "key": { "type": "string" } } } },
        { "name": "type_text", "description": "往当前有焦点的输入框里打字，中文、日文、emoji 等任何文字都行；先点一下输入框。",
          "inputSchema": { "type": "object", "required": ["text"], "properties": { "text": { "type": "string" } } } },
        { "name": "clipboard", "description": "读安卓剪贴板里的文字；给了 text 就把安卓的剪贴板设成它（之后在安卓里长按输入框可以粘贴）。",
          "inputSchema": { "type": "object", "properties": { "text": { "type": "string", "description": "要放进剪贴板的文字；不给就是读" } } } },
        { "name": "shell", "description": "在安卓里执行一条 shell 命令（身份是 shell 用户；userdebug 镜像里可以用 su 0 提权），返回输出和退出码。",
          "inputSchema": { "type": "object", "required": ["command"], "properties": { "command": { "type": "string" } } } },
        { "name": "launch_app", "description": "按包名启动一个应用（相当于在桌面上点它的图标）。",
          "inputSchema": { "type": "object", "required": ["package"], "properties": { "package": { "type": "string", "description": "例如 com.android.settings" } } } },
        { "name": "install_apk", "description": "安装这台电脑上的一个 APK 文件，或者分包（.xapk / .apks / .apkm，里面的 OBB 数据包一起放好）。",
          "inputSchema": { "type": "object", "required": ["path"], "properties": {
              "path": { "type": "string", "description": "安装包在这台电脑上的路径" },
              "replace": { "type": "boolean", "description": "已经装过就覆盖，默认 true" },
              "grant_permissions": { "type": "boolean", "description": "直接授予清单里声明的全部运行时权限，默认 false" } } } },
        { "name": "push_file", "description": "把这台电脑上的一个文件传到安卓里。",
          "inputSchema": { "type": "object", "required": ["local", "remote"], "properties": {
              "local": { "type": "string" }, "remote": { "type": "string", "description": "安卓里的完整路径，例如 /sdcard/Download/a.txt" } } } },
        { "name": "record_start", "description": "开始录屏（画面和声音，MP4），存到这台电脑上。不经过安卓，不影响应用的速度。用 record_stop 停。",
          "inputSchema": { "type": "object", "required": ["path"], "properties": {
              "path": { "type": "string", "description": "存到这台电脑上的哪个 .mp4 文件" } } } },
        { "name": "record_stop", "description": "停止录屏并写完文件，返回文件路径、时长、帧数。", "inputSchema": no_args },
        { "name": "set_location", "description": "定位模拟：让安卓里的 GPS 报这个位置（地图、游戏等应用拿到的就是它）。给 route 时从第一个点开始沿路线匀速走，走完停在终点。",
          "inputSchema": { "type": "object", "properties": {
              "lat": { "type": "number", "description": "纬度（度，北正南负）" },
              "lon": { "type": "number", "description": "经度（度，东正西负）" },
              "alt": { "type": "number", "description": "海拔，米，默认 0" },
              "route": { "type": "array", "items": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                         "description": "沿路线走：[[纬度, 经度], …]，至少两个点。给了就不看 lat / lon" },
              "speed_kmh": { "type": "number", "description": "沿路线走的速度，千米每小时，默认 5（步行）" },
              "loop": { "type": "boolean", "description": "走完回到起点接着绕，默认 false" } } } },
        { "name": "pull_file", "description": "把安卓里的一个文件取回这台电脑。取回失败时本机原来的同名文件不动。",
          "inputSchema": { "type": "object", "required": ["remote", "local"], "properties": {
              "remote": { "type": "string" },
              "local": { "type": "string", "description": "存到哪；是已有的文件夹时放进去，用安卓里的文件名" } } } },
    ])
}

pub fn run(target: Target) -> Result<i32> {
    let stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lines() {
        let line = line.context("读标准输入")?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle(&target, &message),
            Err(e) => Some(error(Value::Null, -32700, format!("不是合法的 JSON：{e}"))),
        };
        if let Some(reply) = reply {
            writeln!(stdout, "{reply}").and_then(|()| stdout.flush()).context("写标准输出")?;
        }
    }
    Ok(0)
}

fn error(id: Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// 处理一条消息。通知（没有 `id`）不需要应答，返回 `None`。
fn handle(target: &Target, message: &Value) -> Option<Value> {
    let id = message.get("id").cloned()?;
    let Some(method) = message["method"].as_str() else {
        return Some(error(id, -32600, "缺少 method".into()));
    };
    let result = match method {
        "initialize" => {
            let wanted = message["params"]["protocolVersion"].as_str().unwrap_or("");
            let version = PROTOCOL_VERSIONS.iter().find(|v| **v == wanted).unwrap_or(&PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "peregrine", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = message["params"]["name"].as_str().unwrap_or("");
            let args = &message["params"]["arguments"];
            // 工具自己出的错不是协议错误：按规范放在结果里，agent 才看得到原因并能换个办法。
            match call(target, name, args) {
                Ok(content) => json!({ "content": content, "isError": false }),
                Err(e) => json!({ "content": [text(format!("{e:#}"))], "isError": true }),
            }
        }
        other => return Some(error(id, -32601, format!("不支持的方法 {other}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn text(s: impl Into<String>) -> Value {
    json!({ "type": "text", "text": s.into() })
}

fn uint(args: &Value, name: &str) -> Result<u32> {
    let value = args[name].as_u64().ok_or_else(|| anyhow!("参数 {name} 应该是一个非负整数"))?;
    u32::try_from(value).map_err(|_| anyhow!("参数 {name} 太大了"))
}

fn string<'a>(args: &'a Value, name: &str) -> Result<&'a str> {
    args[name].as_str().ok_or_else(|| anyhow!("参数 {name} 应该是一个字符串"))
}

const ADB_TIMEOUT: Duration = Duration::from_secs(5);

fn call(target: &Target, name: &str, args: &Value) -> Result<Vec<Value>> {
    let done = || Ok(vec![text("好了")]);
    match name {
        "status" => match target.control() {
            Ok(mut control) => {
                let info = control.call(&Request::Info)?.json;
                Ok(vec![text(format!(
                    "在运行，{}。屏幕 {}x{}，adb 地址 {}。",
                    if info["ready"] == true {
                        "安卓已经开机完成"
                    } else if info["booted"] == true {
                        "安卓桌面已经可用，网络还在连"
                    } else {
                        "安卓还在开机"
                    },
                    info["width"],
                    info["height"],
                    info["adb"].as_str().unwrap_or("（没开）"),
                ))])
            }
            Err(_) => Ok(vec![text("没有在运行。调 start 启动它。")]),
        },
        "start" => {
            let wait = Duration::from_secs(args["wait_s"].as_u64().unwrap_or(120));
            let log = target.dir()?.join("logs").join("boot.log");
            let mut child = match ctl::state(target) {
                ctl::State::NotRunning => Some(spawn_boot(target, &log)?),
                _ => None,
            };
            let started = Instant::now();
            loop {
                if ctl::state(target) == ctl::State::Ready {
                    return Ok(vec![text(format!("安卓已经开机完成（等了 {:.1} 秒）。", started.elapsed().as_secs_f64()))]);
                }
                // 镜像没下载、虚拟化不可用这类错误会让它很快退出，把原因直接报回去。
                if let Some(status) = child.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
                    let reason = std::fs::read_to_string(&log).unwrap_or_default();
                    bail!("安卓没能启动（{status}）：{}", reason.trim());
                }
                if started.elapsed() >= wait {
                    bail!("等了 {} 秒还没开机完成。启动日志在 {}。", wait.as_secs(), log.display());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        "stop" => {
            ctl::stop(target, false)?;
            done()
        }
        "screenshot" => {
            let reply = target.control()?.call(&Request::Screenshot)?;
            let (width, height) = (reply.json["width"].as_u64().unwrap_or(0) as u32, reply.json["height"].as_u64().unwrap_or(0) as u32);
            let png = ctl::encode_png(width, height, &reply.blob)?;
            Ok(vec![json!({ "type": "image", "data": base64(&png), "mimeType": "image/png" }), text(format!("{width}x{height}"))])
        }
        "tap" => {
            let ms = args["hold_ms"].as_u64().unwrap_or(60);
            target.control()?.call(&Request::Tap { x: uint(args, "x")?, y: uint(args, "y")?, ms })?;
            done()
        }
        "swipe" => {
            let ms = args["duration_ms"].as_u64().unwrap_or(300);
            let request = Request::Swipe { x1: uint(args, "x1")?, y1: uint(args, "y1")?, x2: uint(args, "x2")?, y2: uint(args, "y2")?, ms };
            target.control()?.call(&request)?;
            done()
        }
        "key" => {
            let key = string(args, "key")?;
            let key = key.parse::<u16>().map(Key::Code).unwrap_or_else(|_| Key::Name(key.to_string()));
            target.control()?.call(&Request::Key { key, action: KeyAction::Tap })?;
            done()
        }
        "type_text" => {
            ctl::type_text(target, string(args, "text")?)?;
            done()
        }
        "clipboard" => match args["text"].as_str() {
            Some(new) => {
                ctl::set_clipboard(target, new)?;
                done()
            }
            None => Ok(vec![text(ctl::clipboard(target)?)]),
        },
        "shell" => shell(target, string(args, "command")?),
        "launch_app" => {
            let package = string(args, "package")?;
            if package.is_empty() || !package.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_') {
                bail!("{package:?} 不像一个包名");
            }
            let output = target.adb(ADB_TIMEOUT)?.shell(&format!("monkey -p {package} -c android.intent.category.LAUNCHER 1"))?;
            let (out, err) = (output.stdout_text(), String::from_utf8_lossy(&output.stderr).into_owned());
            if !out.contains("Events injected: 1") {
                bail!("没能启动 {package}（没装，或者它没有可以从桌面启动的界面）：{} {}", out.trim(), err.trim());
            }
            Ok(vec![text(format!("已启动 {package}"))])
        }
        "install_apk" => {
            let path = string(args, "path")?;
            let mut options = Vec::new();
            if args["replace"].as_bool().unwrap_or(true) {
                options.push("-r");
            }
            if args["grant_permissions"].as_bool().unwrap_or(false) {
                options.push("-g");
            }
            let adb = target.adb(ADB_TIMEOUT)?;
            let done =
                peregrine_adb::package::install_file(&adb, std::path::Path::new(path), &options, &mut |_, _| {})?;
            Ok(vec![text(format!("已安装（{}）。", crate::ctl::describe_installed(&done)))])
        }
        "push_file" => {
            let (local, remote) = (string(args, "local")?, string(args, "remote")?);
            let mut file = std::fs::File::open(local).with_context(|| format!("打开 {local}"))?;
            let bytes = target.adb(ADB_TIMEOUT)?.push(&mut file, remote, 0o644, 0)?;
            Ok(vec![text(format!("传了 {bytes} 字节。"))])
        }
        "set_location" => {
            let alt = args["alt"].as_f64().unwrap_or(0.0);
            let request = match args["route"].as_array() {
                Some(route) => {
                    let points = route
                        .iter()
                        .map(|p| match (p[0].as_f64(), p[1].as_f64()) {
                            (Some(lat), Some(lon)) => Ok((lat, lon)),
                            _ => Err(anyhow::anyhow!("route 里的每个点要是 [纬度, 经度]")),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let speed_kmh = args["speed_kmh"].as_f64().unwrap_or(peregrine_runtime::location::DEFAULT_SPEED_KMH);
                    Request::LocationRoute { points, speed_kmh, looped: args["loop"].as_bool().unwrap_or(false), alt }
                }
                None => match (args["lat"].as_f64(), args["lon"].as_f64()) {
                    (Some(lat), Some(lon)) => Request::Location { lat, lon, alt },
                    _ => bail!("要给 lat 和 lon（或者 route）"),
                },
            };
            let reply = target.control()?.call(&request)?;
            Ok(vec![text(format!("定位现在是：{}", reply.json))])
        }
        "record_start" => {
            let path = std::path::absolute(string(args, "path")?)?;
            let rotation = ctl::android_rotation(target);
            target.control()?.call(&Request::Record { file: path.to_string_lossy().into_owned(), rotation })?;
            Ok(vec![text(format!("开始录屏：{}。用 record_stop 停。", path.display()))])
        }
        "record_stop" => {
            let reply = target.control()?.call(&Request::RecordStop)?;
            let j = &reply.json;
            Ok(vec![text(format!(
                "录好了：{}（{:.1} 秒，{} 帧，{} 字节，{}）",
                j["file"].as_str().unwrap_or("?"),
                j["seconds"].as_f64().unwrap_or(0.0),
                j["frames"].as_u64().unwrap_or(0),
                j["size"].as_u64().unwrap_or(0),
                if j["audio"].as_bool() == Some(true) { "有声音" } else { "没有声音：这台安卓启动时没开声卡" }
            ))])
        }
        "pull_file" => {
            let (remote, local) = (string(args, "remote")?, string(args, "local")?);
            let (bytes, saved) = crate::ctl::pull_file(target, remote, std::path::Path::new(local))?;
            Ok(vec![text(format!("取回 {bytes} 字节，存在 {}。", saved.display()))])
        }
        other => bail!("没有叫 {other} 的工具"),
    }
}

/// 一次回给 agent 的输出最多这么多字节，再多就截断（日志之类的应该自己先过滤）。
const SHELL_OUTPUT_LIMIT: usize = 64 * 1024;

fn shell(target: &Target, command: &str) -> Result<Vec<Value>> {
    let output = target.adb(ADB_TIMEOUT)?.shell(command)?;
    let mut out = output.stdout_text();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        out.push_str("\n[stderr]\n");
        out.push_str(&stderr);
    }
    if out.len() > SHELL_OUTPUT_LIMIT {
        let mut cut = SHELL_OUTPUT_LIMIT;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n[输出太长，后面的截掉了]");
    }
    match output.exit_code {
        Some(0) | None => {}
        Some(code) => out.push_str(&format!("\n[退出码 {code}]")),
    }
    if out.trim().is_empty() {
        out = "（没有输出）".into();
    }
    Ok(vec![text(out)])
}

/// 另起一个进程启动安卓。它和我们脱钩：agent 那边把 MCP 服务关了，安卓照样跑着。
fn spawn_boot(target: &Target, log_path: &std::path::Path) -> Result<std::process::Child> {
    if !cfg!(target_arch = "aarch64") {
        bail!("x86_64 主机的虚拟机模型还在开发中，目前只有 arm64 主机能启动安卓。");
    }
    let dir = target.dir()?;
    if let Some(logs) = log_path.parent() {
        std::fs::create_dir_all(logs).with_context(|| format!("创建 {}", logs.display()))?;
    }
    let log = std::fs::File::create(log_path).context("创建启动日志")?;
    let mut command = std::process::Command::new(std::env::current_exe().context("找不到自己的可执行文件")?);
    command
        .arg("--instance")
        .arg(&dir)
        .args(["boot", "--quiet", "--no-serial-logcat"])
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 自成一个进程组：终端或 agent 给 MCP 服务这一组发的信号不会带走它。
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn().context("启动 peregrine boot")
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个里面没有虚拟机在跑的实例目录。
    fn idle_target() -> (Target, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("peregrine-mcp-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        (Target::at(dir.clone()), dir)
    }

    fn ask(target: &Target, message: Value) -> Value {
        handle(target, &message).expect("带 id 的请求一定有应答")
    }

    #[test]
    fn base64_matches_the_rfc_examples() {
        let cases = [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")];
        for (plain, encoded) in cases {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn handshake_and_tool_list() {
        let (target, dir) = idle_target();
        let hello = ask(&target, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } }));
        assert_eq!(hello["id"], 1);
        assert_eq!(hello["result"]["protocolVersion"], "2025-03-26", "客户端要的版本我们会说，就用它的");
        assert_eq!(hello["result"]["serverInfo"]["name"], "peregrine");
        let hello = ask(&target, json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "1999-01-01" } }));
        assert_eq!(hello["result"]["protocolVersion"], PROTOCOL_VERSIONS[0], "不认识的版本回我们最新的");

        assert!(handle(&target, &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none(), "通知不应答");
        assert_eq!(ask(&target, json!({ "jsonrpc": "2.0", "id": "p", "method": "ping" }))["result"], json!({}));

        let list = ask(&target, json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }));
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for expected in ["status", "start", "stop", "screenshot", "tap", "swipe", "key", "type_text", "clipboard", "shell", "launch_app", "install_apk", "record_start", "record_stop", "set_location"] {
            assert!(names.contains(&expected), "缺工具 {expected}");
        }
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object", "{} 的参数说明必须是对象", tool["name"]);
            assert!(!tool["description"].as_str().unwrap().is_empty());
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn errors_are_reported_where_the_agent_can_see_them() {
        let (target, dir) = idle_target();
        // 协议层面的错：不认识的方法。
        let reply = ask(&target, json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" }));
        assert_eq!(reply["error"]["code"], -32601);

        // 工具层面的错放在结果里。
        let call = |name: &str, args: Value| {
            ask(&target, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": name, "arguments": args } }))["result"].clone()
        };
        let unknown = call("fly", json!({}));
        assert_eq!(unknown["isError"], true);
        assert!(unknown["content"][0]["text"].as_str().unwrap().contains("fly"));

        // 没有虚拟机在跑：status 如实说，别的工具报错而不是卡住。
        let status = call("status", json!({}));
        assert_eq!(status["isError"], false);
        assert!(status["content"][0]["text"].as_str().unwrap().contains("没有在运行"));
        assert_eq!(call("screenshot", json!({}))["isError"], true);
        assert_eq!(call("tap", json!({ "x": 1, "y": 2 }))["isError"], true);

        // 参数在碰虚拟机之前就检查。
        let bad = call("launch_app", json!({ "package": "a; rm -rf /" }));
        assert!(bad["content"][0]["text"].as_str().unwrap().contains("包名"));
        assert_eq!(call("type_text", json!({ "text": "中文" }))["isError"], true);
        std::fs::remove_dir_all(dir).ok();
    }
}
