//! 用一个假的 adbd 检验客户端：它严格按协议行事（每块数据等确认、拒绝不认识的服务），
//! 并且故意把分组拆在数据包边界上，逼客户端正确重组。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::conn::*;
use crate::{Adb, Error, ShellOutput};

const FAKE_MAX_PAYLOAD: usize = 256 << 10;

#[derive(Default)]
struct Seen {
    files: HashMap<String, (u32, Vec<u8>)>,
    /// 推上来的文件的修改时间（DONE 里带的）。
    mtimes: HashMap<String, u32>,
    /// 内容以 `flaky` 开头的文件第一次推时失败（模拟传到一半磁盘满了），记下推过哪些。
    flaked: std::collections::HashSet<String>,
    /// 每次安装收到的命令行、字节数和逐字节和。
    installs: Vec<(String, u64, u32)>,
    /// 分包安装会话和 shell 里 mkdir 的经过，一步一行。
    steps: Vec<String>,
    /// 「slow:」服务里第一块数据被确认的时刻。
    first_ack: Option<Instant>,
    largest_packet: usize,
}

struct Fake {
    socket: TcpStream,
    seen: Seen,
}

impl Fake {
    fn recv(&mut self) -> Option<Packet> {
        let packet = read_packet(&mut self.socket).ok()?;
        self.seen.largest_packet = self.seen.largest_packet.max(packet.data.len());
        Some(packet)
    }

    fn send(&mut self, command: u32, arg0: u32, arg1: u32, data: &[u8]) {
        let _ = write_packet(&mut self.socket, command, arg0, arg1, data, true);
    }

    /// 收这条流上的下一个包；别的（已经结束的）流迟到的包跳过。
    fn recv_on(&mut self, local: u32) -> Option<Packet> {
        loop {
            let packet = self.recv()?;
            if packet.arg1 == local {
                return Some(packet);
            }
            assert!(packet.command != A_OPEN, "一条流还没结束，对方又开了一条（假设备一次只服务一条）");
        }
    }

    /// 发一块数据并等对方确认。
    fn write(&mut self, local: u32, remote: u32, data: &[u8]) {
        self.send(A_WRTE, local, remote, data);
        let ack = self.recv_on(local).expect("对方应确认收到的数据");
        assert_eq!((ack.command, ack.arg0), (A_OKAY, remote));
    }

    /// 收对方的下一块数据并确认；对方关闭了流就返回 `None`。
    fn read(&mut self, local: u32, remote: u32) -> Option<Vec<u8>> {
        let packet = self.recv_on(local)?;
        match packet.command {
            A_WRTE => {
                assert_eq!(packet.arg0, remote);
                self.send(A_OKAY, local, remote, &[]);
                Some(packet.data)
            }
            A_CLSE => None,
            other => panic!("流上出现了意外的包 {other:#x}"),
        }
    }

    /// 读到 `buf` 至少有 `need` 字节。
    fn fill(&mut self, buf: &mut Vec<u8>, need: usize, local: u32, remote: u32) -> bool {
        while buf.len() < need {
            match self.read(local, remote) {
                Some(data) => buf.extend(data),
                None => return false,
            }
        }
        true
    }

    fn run(mut self, require_auth: bool) -> Seen {
        let hello = self.recv().expect("对方应先打招呼");
        assert_eq!(hello.command, A_CNXN);
        assert!(String::from_utf8_lossy(&hello.data).starts_with("host::features="));
        if require_auth {
            self.send(A_AUTH, 1, 0, &[7u8; 20]);
            return self.seen;
        }
        self.send(
            A_CNXN,
            0x0100_0001,
            FAKE_MAX_PAYLOAD as u32,
            b"device::ro.product.name=fake;ro.product.model=Fake Phone;features=shell_v2,cmd\0",
        );
        let mut next_id = 100;
        while let Some(packet) = self.recv() {
            if packet.command != A_OPEN {
                continue; // 上一条流迟到的关闭或确认
            }
            let (local, remote) = (next_id, packet.arg0);
            next_id += 1;
            let service = String::from_utf8_lossy(&packet.data).trim_end_matches('\0').to_string();
            self.serve(local, remote, &service);
        }
        self.seen
    }

    fn serve(&mut self, local: u32, remote: u32, service: &str) {
        let shell_packet = |kind: u8, data: &[u8]| {
            let mut out = vec![kind];
            out.extend((data.len() as u32).to_le_bytes());
            out.extend(data);
            out
        };
        if service == "shell,v2,raw:echo hi" {
            self.send(A_OKAY, local, remote, &[]);
            // 两个分组挤在一个数据包里。
            let mut both = shell_packet(1, b"hi\n");
            both.extend(shell_packet(2, b"oops\n"));
            self.write(local, remote, &both);
            // 一个分组拆在两个数据包里。
            let exit = shell_packet(3, &[7]);
            self.write(local, remote, &exit[..3]);
            self.write(local, remote, &exit[3..]);
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(args) = service.strip_prefix("exec:cmd package install-create") {
            self.send(A_OKAY, local, remote, &[]);
            self.seen.steps.push(format!("create{args}"));
            self.write(local, remote, b"Success: created install session [77]\n");
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(args) = service.strip_prefix("exec:cmd package install-write ") {
            // -S <字节数> <会话> <名字> -
            self.send(A_OKAY, local, remote, &[]);
            let words: Vec<&str> = args.split(' ').collect();
            let size: u64 = words[1].parse().unwrap();
            let (mut got, mut sum) = (0u64, 0u32);
            while got < size {
                let Some(data) = self.read(local, remote) else { return };
                got += data.len() as u64;
                sum = data.iter().fold(sum, |acc, &b| acc.wrapping_add(b as u32));
            }
            self.seen.steps.push(format!("write {} {} {got} {sum}", words[2], words[3]));
            let verdict = if words[3].contains("bad") {
                b"Failure [INSTALL_FAILED_INVALID_APK]\n".to_vec()
            } else {
                format!("Success: streamed {got} bytes\n").into_bytes()
            };
            self.write(local, remote, &verdict);
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(id) = service.strip_prefix("exec:cmd package install-commit ") {
            self.send(A_OKAY, local, remote, &[]);
            self.seen.steps.push(format!("commit {id}"));
            self.write(local, remote, b"Success\n");
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(id) = service.strip_prefix("exec:cmd package install-abandon ") {
            self.send(A_OKAY, local, remote, &[]);
            self.seen.steps.push(format!("abandon {id}"));
            self.write(local, remote, b"Success\n");
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(probe) = service.strip_prefix("shell,v2,raw:mkdir -p ") {
            // package.rs 的 obb_in_place：建目录，并报数据包现在的大小和修改时间。
            self.send(A_OKAY, local, remote, &[]);
            let (dir, rest) = probe.split_once(" && { stat -c '%s %Y' ").expect("建目录时顺便看数据包在不在");
            let file = rest.split_once(" 2>/dev/null").unwrap().0;
            self.seen.steps.push(format!("mkdir {dir}"));
            if let Some((_, content)) = self.seen.files.get(file) {
                let stat = format!("{} {}\n", content.len(), self.seen.mtimes.get(file).copied().unwrap_or(0));
                self.write(local, remote, &shell_packet(1, stat.as_bytes()));
            }
            self.write(local, remote, &shell_packet(3, &[0]));
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(args) = service.strip_prefix("shell,v2,raw:mv -f ") {
            self.send(A_OKAY, local, remote, &[]);
            let (from, to) = args.split_once(' ').unwrap();
            self.seen.steps.push(format!("mv {from} {to}"));
            let moved = self.seen.files.remove(from);
            let code = match moved {
                Some(file) => {
                    self.seen.files.insert(to.to_string(), file);
                    if let Some(mtime) = self.seen.mtimes.remove(from) {
                        self.seen.mtimes.insert(to.to_string(), mtime);
                    }
                    0
                }
                None => 1,
            };
            self.write(local, remote, &shell_packet(3, &[code]));
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(path) = service.strip_prefix("shell,v2,raw:rm -f ") {
            self.send(A_OKAY, local, remote, &[]);
            self.seen.steps.push(format!("rm {path}"));
            self.seen.files.remove(path);
            self.seen.mtimes.remove(path);
            self.write(local, remote, &shell_packet(3, &[0]));
            self.send(A_CLSE, local, remote, &[]);
        } else if let Some(args) = service.strip_prefix("exec:cmd package install") {
            self.send(A_OKAY, local, remote, &[]);
            let size: u64 = args.rsplit(' ').next().unwrap().parse().unwrap();
            let (mut got, mut sum) = (0u64, 0u32);
            while got < size {
                let Some(data) = self.read(local, remote) else { return };
                got += data.len() as u64;
                sum = data.iter().fold(sum, |acc, &b| acc.wrapping_add(b as u32));
            }
            self.seen.installs.push((args.trim().to_string(), got, sum));
            let verdict: &[u8] =
                if args.contains("--bad") { b"Failure [INSTALL_FAILED_INVALID_APK]\n" } else { b"Success\n" };
            self.write(local, remote, verdict);
            self.send(A_CLSE, local, remote, &[]);
        } else if service == "sync:" {
            self.send(A_OKAY, local, remote, &[]);
            self.sync(local, remote);
        } else if service == "slow:" {
            self.send(A_OKAY, local, remote, &[]);
            self.write(local, remote, b"one");
            self.seen.first_ack = Some(Instant::now());
            self.write(local, remote, b"two");
            self.send(A_CLSE, local, remote, &[]);
        } else {
            // 不认识的服务：按协议用「关闭」拒绝，自己这边的编号填 0。
            self.send(A_CLSE, 0, remote, &[]);
        }
    }

    fn sync(&mut self, local: u32, remote: u32) {
        let mut buf = Vec::new();
        loop {
            if !self.fill(&mut buf, 8, local, remote) {
                return;
            }
            let id: [u8; 4] = buf[..4].try_into().unwrap();
            let len = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
            buf.drain(..8);
            match &id {
                b"SEND" => {
                    assert!(self.fill(&mut buf, len, local, remote));
                    let spec = String::from_utf8(buf.drain(..len).collect()).unwrap();
                    let (path, mode) = spec.rsplit_once(',').unwrap();
                    let mut content = Vec::new();
                    let mtime = loop {
                        assert!(self.fill(&mut buf, 8, local, remote));
                        let id: [u8; 4] = buf[..4].try_into().unwrap();
                        let len = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
                        buf.drain(..8);
                        if &id == b"DONE" {
                            break len as u32;
                        }
                        assert_eq!(&id, b"DATA");
                        assert!(len <= 64 << 10, "数据块不能超过 64K");
                        assert!(self.fill(&mut buf, len, local, remote));
                        content.extend(buf.drain(..len));
                    };
                    let flaky = content.starts_with(b"flaky") && self.seen.flaked.insert(path.to_string());
                    if path.starts_with("/readonly/") || flaky {
                        let message: &[u8] = if flaky { b"No space left on device" } else { b"Read-only file system" };
                        let mut reply = b"FAIL".to_vec();
                        reply.extend((message.len() as u32).to_le_bytes());
                        reply.extend(message);
                        self.write(local, remote, &reply);
                    } else {
                        self.seen.files.insert(path.to_string(), (mode.parse().unwrap(), content));
                        self.seen.mtimes.insert(path.to_string(), mtime);
                        self.write(local, remote, b"OKAY\0\0\0\0");
                    }
                }
                b"RECV" => {
                    assert!(self.fill(&mut buf, len, local, remote));
                    let path = String::from_utf8(buf.drain(..len).collect()).unwrap();
                    let mut reply = Vec::new();
                    match self.seen.files.get(&path) {
                        Some((_, content)) => {
                            for block in content.chunks(64 << 10) {
                                reply.extend(b"DATA");
                                reply.extend((block.len() as u32).to_le_bytes());
                                reply.extend(block);
                            }
                            reply.extend(b"DONE\0\0\0\0");
                        }
                        None => {
                            let message = b"No such file or directory";
                            reply.extend(b"FAIL");
                            reply.extend((message.len() as u32).to_le_bytes());
                            reply.extend(message);
                        }
                    }
                    // 故意用和数据块边界无关的大小切包。
                    for piece in reply.chunks(100_003) {
                        self.write(local, remote, piece);
                    }
                }
                b"QUIT" => {
                    self.send(A_CLSE, local, remote, &[]);
                    return;
                }
                other => panic!("假设备不认识的文件传输请求 {:?}", String::from_utf8_lossy(other)),
            }
        }
    }
}

fn start(require_auth: bool) -> (std::net::SocketAddr, JoinHandle<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let device = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        Fake { socket, seen: Seen::default() }.run(require_auth)
    });
    (addr, device)
}

fn connect() -> (Adb, JoinHandle<Seen>) {
    let (addr, device) = start(false);
    (Adb::connect_tcp(addr, Duration::from_secs(5)).unwrap(), device)
}

fn sample(len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect()
}

#[test]
fn handshake_reports_what_the_device_said() {
    let (adb, _device) = connect();
    assert_eq!(adb.info().properties["ro.product.model"], "Fake Phone");
    assert!(adb.info().features.contains("shell_v2") && adb.info().features.contains("cmd"));
    assert_eq!(adb.info().max_payload, FAKE_MAX_PAYLOAD);
}

#[test]
fn devices_that_demand_authentication_are_reported_as_such() {
    let (addr, _device) = start(true);
    assert!(matches!(Adb::connect_tcp(addr, Duration::from_secs(5)), Err(Error::AuthRequired)));
}

#[test]
fn shell_separates_stdout_stderr_and_exit_code() {
    let (adb, _device) = connect();
    let output = adb.shell("echo hi").unwrap();
    assert_eq!(output, ShellOutput { stdout: b"hi\n".to_vec(), stderr: b"oops\n".to_vec(), exit_code: Some(7) });
    // 同一条连接可以接着用。
    assert_eq!(adb.shell("echo hi").unwrap().stdout_text(), "hi\n");
}

#[test]
fn a_connection_left_idle_longer_than_the_handshake_timeout_still_works() {
    // 握手的超时只管握手：之后连接空闲多久都不该断（Windows 上曾经空闲超过它就断了）。
    let (addr, _device) = start(false);
    let adb = Adb::connect_tcp(addr, Duration::from_millis(300)).unwrap();
    thread::sleep(Duration::from_millis(900));
    assert_eq!(adb.shell("echo hi").unwrap().stdout_text(), "hi\n");
}

#[test]
fn unknown_services_are_refused_without_breaking_the_connection() {
    let (adb, _device) = connect();
    assert!(matches!(adb.open("nonsense:"), Err(Error::OpenRefused(s)) if s == "nonsense:"));
    assert_eq!(adb.shell("echo hi").unwrap().exit_code, Some(7));
}

#[test]
fn install_streams_the_whole_package_in_full_sized_packets() {
    let (adb, device) = connect();
    let apk = sample(700_000);
    adb.install(&mut &apk[..], apk.len() as u64, &["-r", "two words"]).unwrap();
    let failure = adb.install(&mut &apk[..1000], 1000, &["--bad"]).unwrap_err();
    assert!(matches!(&failure, Error::InstallFailed(m) if m == "Failure [INSTALL_FAILED_INVALID_APK]"), "{failure}");
    let short = adb.install(&mut &apk[..10], 20, &[]).unwrap_err();
    assert!(matches!(short, Error::InstallFailed(_)));
    drop(adb);

    let seen = device.join().unwrap();
    let sum = apk.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
    assert_eq!(seen.installs[0], ("-r 'two words' -S 700000".to_string(), 700_000, sum));
    assert_eq!(seen.installs[1].0, "--bad -S 1000");
    assert_eq!(seen.largest_packet, FAKE_MAX_PAYLOAD, "大块数据应装满设备允许的最大包");
}

#[test]
fn files_round_trip_through_push_and_pull() {
    let (adb, device) = connect();
    let content = sample(300_000);
    assert_eq!(adb.push(&mut &content[..], "/data/local/tmp/a.bin", 0o644, 1_700_000_000).unwrap(), 300_000);
    assert_eq!(adb.push(&mut &b""[..], "/data/local/tmp/empty", 0o600, 0).unwrap(), 0);

    let mut back = Vec::new();
    assert_eq!(adb.pull("/data/local/tmp/a.bin", &mut back).unwrap(), 300_000);
    assert_eq!(back, content);

    let missing = adb.pull("/nope", &mut Vec::new()).unwrap_err();
    assert!(matches!(&missing, Error::Sync(m) if m == "No such file or directory"), "{missing}");
    let denied = adb.push(&mut &content[..10], "/readonly/x", 0o644, 0).unwrap_err();
    assert!(matches!(&denied, Error::Sync(m) if m == "Read-only file system"), "{denied}");
    drop(adb);

    let seen = device.join().unwrap();
    assert_eq!(seen.files["/data/local/tmp/a.bin"], (0o100644, content));
    assert_eq!(seen.files["/data/local/tmp/empty"], (0o100600, Vec::new()));
}

#[test]
fn pulling_into_a_file_replaces_it_only_once_everything_arrived() {
    let (adb, device) = connect();
    let content = sample(200_000);
    adb.push(&mut &content[..], "/sdcard/a.bin", 0o644, 0).unwrap();
    let dir = std::env::temp_dir().join(format!("peregrine-adb-pull-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let local = dir.join("a.bin");
    std::fs::write(&local, b"old").unwrap();

    // 设备上没有这个文件：本机原来的不动，也不留临时文件。
    assert!(adb.pull_to_file("/nope", &local).is_err());
    assert_eq!(std::fs::read(&local).unwrap(), b"old");
    // 连不上（本机这边就失败）时也一样。
    assert!(adb.pull_to_file("/sdcard/a.bin", &dir.join("没有的目录").join("a.bin")).is_err());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    assert_eq!(adb.pull_to_file("/sdcard/a.bin", &local).unwrap(), 200_000);
    assert_eq!(std::fs::read(&local).unwrap(), content);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
    drop(adb);
    device.join().unwrap();
}

#[test]
fn a_failed_obb_leaves_the_app_installed_and_a_retry_only_sends_what_is_missing() {
    use crate::zip::tests::{build, Method};
    let (adb, device) = connect();
    let dir = "/sdcard/Android/obb/com.example.game";
    // 上次留下的旧数据包：这次没放好时它不能被换成半个。
    adb.push(&mut &b"old patch"[..], &format!("{dir}/patch.3.com.example.game.obb"), 0o644, 1).unwrap();
    let xapk = build(
        &[
            ("com.example.game.apk", b"base", Method::Stored),
            ("Android/obb/com.example.game/main.3.com.example.game.obb", b"game data", Method::Stored),
            ("Android/obb/com.example.game/patch.3.com.example.game.obb", b"flaky patch", Method::Stored),
        ],
        true,
    );
    let file = TempFile::new("retry.xapk", &xapk);

    let error = crate::package::install_file(&adb, &file.0, &[], &mut |_, _| {}).unwrap_err();
    let Error::ObbIncomplete { placed, total, file: failed, cause } = &error else { panic!("{error}") };
    assert_eq!((*placed, *total, failed.as_str()), (1, 2, "patch.3.com.example.game.obb"));
    assert!(matches!(&**cause, Error::Sync(m) if m.contains("No space left")), "{cause}");
    assert!(error.to_string().contains("应用装好了"), "{error}");

    // 再装一次同一个文件：放好的那个不再传，补上没放好的。
    let installed = crate::package::install_file(&adb, &file.0, &[], &mut |_, _| {}).unwrap();
    assert_eq!((installed.obbs, installed.reused), (2, 1));
    drop(adb);
    let seen = device.join().unwrap();

    assert_eq!(seen.steps.iter().filter(|s| s.starts_with("commit")).count(), 2, "{:?}", seen.steps);
    let main_moves = seen.steps.iter().filter(|s| s.starts_with("mv") && s.ends_with("/main.3.com.example.game.obb"));
    assert_eq!(main_moves.count(), 1, "放好的数据包第二次不应再传：{:?}", seen.steps);
    // 第一次失败后删掉了传到一半的临时文件，旧的那个一直没被换成半个。
    let first_fail = seen.steps.iter().position(|s| s.starts_with("rm ")).expect("失败后应删临时文件");
    assert!(seen.steps[first_fail].ends_with(".patch.3.com.example.game.obb.peregrine-part"), "{:?}", seen.steps);
    assert_eq!(seen.files[&format!("{dir}/patch.3.com.example.game.obb")].1, b"flaky patch");
    assert_eq!(seen.files[&format!("{dir}/main.3.com.example.game.obb")].1, b"game data");
    assert!(!seen.files.keys().any(|k| k.ends_with(".peregrine-part")), "{:?}", seen.files.keys());
}

#[test]
fn data_is_acknowledged_only_once_the_reader_takes_it() {
    let (adb, device) = connect();
    let mut stream = adb.open("slow:").unwrap();
    thread::sleep(Duration::from_millis(150));
    let before_read = Instant::now();
    let mut all = Vec::new();
    stream.read_to_end(&mut all).unwrap();
    assert_eq!(all, b"onetwo");
    assert!(stream.write_all(b"x").is_err(), "对端关闭之后写入应失败");
    drop(stream);
    drop(adb);
    let seen = device.join().unwrap();
    assert!(seen.first_ack.unwrap() >= before_read, "没人读的时候不应确认，否则设备会不停地发");
}

#[test]
fn a_dropped_connection_fails_pending_and_future_operations() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let device = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = read_packet(&mut socket).unwrap();
        write_packet(&mut socket, A_CNXN, 0x0100_0000, 4096, b"device::", true).unwrap();
        // 收到开流请求后直接断线。
        let _ = read_packet(&mut socket).unwrap();
    });
    let adb = Adb::connect_tcp(addr, Duration::from_secs(5)).unwrap();
    assert!(adb.open("shell:ls").is_err());
    device.join().unwrap();
    assert!(matches!(adb.open("shell:ls"), Err(Error::Io(_))));
    // 握手里设备没报功能时，shell 退回到老的方式；这里连接已断，只要求它报错而不是卡住。
    assert!(adb.shell("ls").is_err());
}

#[test]
fn one_connection_can_be_shared_between_threads() {
    fn shareable<T: Send + Sync>(_: &T) {}
    let (adb, _device) = connect();
    shareable(&adb);
}

fn sum(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32))
}

/// 测试用的临时文件，丢掉时删除。
struct TempFile(std::path::PathBuf);

impl TempFile {
    fn new(name: &str, bytes: &[u8]) -> TempFile {
        let path = std::env::temp_dir().join(format!("peregrine-adb-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        TempFile(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn bundles_install_in_one_session_and_obbs_land_where_the_game_looks() {
    use crate::zip::tests::{build, Method};
    let (adb, device) = connect();
    let base = sample(600_000);
    let xapk = build(
        &[
            ("manifest.json", b"{}", Method::Deflate),
            ("com.example.game.apk", &base, Method::Stored),
            ("config.arm64_v8a.apk", b"split split split", Method::Deflate),
            ("Android/obb/com.example.game/main.3.com.example.game.obb", b"game data", Method::Stored),
        ],
        true,
    );
    let file = TempFile::new("game.XAPK", &xapk);
    let mut last = (0, 0);
    let installed =
        crate::package::install_file(&adb, &file.0, &["-r"], &mut |done, total| last = (done, total)).unwrap();
    let total = 600_000 + 17 + 9;
    assert_eq!(installed, crate::package::Installed { apks: 2, obbs: 1, reused: 0, bytes: total });
    assert_eq!(last, (total, total));
    drop(adb);
    let seen = device.join().unwrap();
    assert_eq!(
        seen.steps,
        [
            "create -r --install-reason 4 -S 600017".to_string(),
            format!("write 77 0_com.example.game.apk 600000 {}", sum(&base)),
            format!("write 77 1_config.arm64_v8a.apk 17 {}", sum(b"split split split")),
            "commit 77".to_string(),
            "mkdir /sdcard/Android/obb/com.example.game".to_string(),
            // 先传到旁边的临时名字，传完才改成游戏认的名字。
            "mv /sdcard/Android/obb/com.example.game/.main.3.com.example.game.obb.peregrine-part \
             /sdcard/Android/obb/com.example.game/main.3.com.example.game.obb"
                .to_string(),
        ]
    );
    let obb = &seen.files["/sdcard/Android/obb/com.example.game/main.3.com.example.game.obb"];
    assert_eq!(obb, &(0o100644, b"game data".to_vec()));
}

#[test]
fn a_failed_or_corrupt_split_abandons_the_session() {
    use crate::zip::tests::{build, Method};
    let (adb, device) = connect();
    let rejected = TempFile::new(
        "rejected.apks",
        &build(&[("base.apk", b"base", Method::Stored), ("bad.apk", b"x", Method::Stored)], false),
    );
    let error = crate::package::install_file(&adb, &rejected.0, &[], &mut |_, _| {}).unwrap_err();
    assert!(matches!(&error, Error::InstallFailed(reply) if reply.contains("INSTALL_FAILED_INVALID_APK")), "{error}");

    let mut bytes = build(&[("base.apk", b"0123456789", Method::Stored)], false);
    bytes[30 + 8 + 9] ^= 1; // 改坏数据的最后一个字节
    let corrupt = TempFile::new("corrupt.apkm", &bytes);
    let error = crate::package::install_file(&adb, &corrupt.0, &[], &mut |_, _| {}).unwrap_err();
    assert!(matches!(&error, Error::BadPackage(why) if why.contains("校验和不对")), "{error}");

    let empty = TempFile::new("empty.xapk", &build(&[("readme.txt", b"hi", Method::Stored)], false));
    let error = crate::package::install_file(&adb, &empty.0, &[], &mut |_, _| {}).unwrap_err();
    assert!(matches!(&error, Error::BadPackage(why) if why.contains("没有 APK")), "{error}");
    drop(adb);
    let steps = device.join().unwrap().steps;
    assert_eq!(steps.iter().filter(|s| s.starts_with("abandon 77")).count(), 2, "{steps:?}");
    assert!(!steps.iter().any(|s| s.starts_with("commit")), "{steps:?}");
}

#[test]
fn a_plain_apk_goes_through_the_single_install() {
    let (adb, device) = connect();
    let apk = sample(70_000);
    let file = TempFile::new("app.apk", &apk);
    let installed = crate::package::install_file(&adb, &file.0, &["-r"], &mut |_, _| {}).unwrap();
    assert_eq!(installed.apks, 1);
    drop(adb);
    assert_eq!(device.join().unwrap().installs, [("-r --install-reason 4 -S 70000".to_string(), 70_000, sum(&apk))]);
}
