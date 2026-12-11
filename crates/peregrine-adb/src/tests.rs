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
    /// 每次安装收到的命令行、字节数和逐字节和。
    installs: Vec<(String, u64, u32)>,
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
                    loop {
                        assert!(self.fill(&mut buf, 8, local, remote));
                        let id: [u8; 4] = buf[..4].try_into().unwrap();
                        let len = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
                        buf.drain(..8);
                        if &id == b"DONE" {
                            break;
                        }
                        assert_eq!(&id, b"DATA");
                        assert!(len <= 64 << 10, "数据块不能超过 64K");
                        assert!(self.fill(&mut buf, len, local, remote));
                        content.extend(buf.drain(..len));
                    }
                    if path.starts_with("/readonly/") {
                        let message = b"Read-only file system";
                        let mut reply = b"FAIL".to_vec();
                        reply.extend((message.len() as u32).to_le_bytes());
                        reply.extend(message);
                        self.write(local, remote, &reply);
                    } else {
                        self.seen.files.insert(path.to_string(), (mode.parse().unwrap(), content));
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
