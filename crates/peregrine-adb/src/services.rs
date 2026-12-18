//! 建在流之上的常用服务：shell、装包、传文件。

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::conn::{Adb, AdbStream};
use crate::{Error, Result};

/// 文件传输协议里单个数据块的上限。
const SYNC_DATA_MAX: usize = 64 << 10;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// 老设备不报退出码，这时是 `None`（它们的标准错误也并在 `stdout` 里）。
    pub exit_code: Option<i32>,
}

impl ShellOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellChunk<'a> {
    Stdout(&'a [u8]),
    Stderr(&'a [u8]),
}

/// 尽量读满 `buf`，返回实际读到的字节数（小于 `buf.len()` 说明流结束了）。
fn read_full(reader: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// 把 `src` 里恰好 `size` 字节写进流（`pm install` 一类从标准输入读包的命令），再读回它的回答（去掉首尾空白）。
fn send_sized(stream: &mut AdbStream, src: &mut dyn Read, size: u64) -> Result<String> {
    // 每次写满一个数据包再发：每个包都要等一次确认，包越大往返越少。
    let mut buf = vec![0u8; stream.max_payload()];
    let mut left = size;
    while left > 0 {
        let want = buf.len().min(left.min(usize::MAX as u64) as usize);
        let n = read_full(src, &mut buf[..want])?;
        if n == 0 {
            return Err(Error::InstallFailed(format!("安装包比声明的 {size} 字节短")));
        }
        // 设备可能读到一半就报错并关闭（比如空间不够）；这时去读它的错误信息，而不是报「管道断了」。
        if stream.write_all(&buf[..n]).is_err() {
            break;
        }
        left -= n as u64;
    }
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply)?;
    let reply = String::from_utf8_lossy(&reply).trim().to_string();
    if reply.is_empty() {
        return Err(Error::InstallFailed("设备没有给出结果就断开了".into()));
    }
    Ok(reply)
}

/// 见 [`Adb::install_session`]。没提交就丢掉时放弃这个会话（安卓删掉已经写进去的部分）。
pub struct InstallSession<'a> {
    adb: &'a Adb,
    id: u32,
    finished: bool,
}

impl InstallSession<'_> {
    /// 写进一个 APK。`name` 只用来在会话里区分各个文件；`size` 必须是 `apk` 能读出的确切字节数。
    pub fn write(&mut self, name: &str, apk: &mut dyn Read, size: u64) -> Result<()> {
        let command = format!("exec:cmd package install-write -S {size} {} {} -", self.id, quote(name));
        let mut stream = self.adb.open(&command)?;
        let reply = send_sized(&mut stream, apk, size)?;
        if reply.starts_with("Success") {
            Ok(())
        } else {
            Err(Error::InstallFailed(reply))
        }
    }

    /// 一起安装写进去的全部 APK。
    pub fn commit(mut self) -> Result<()> {
        // 提交失败时安卓自己会删掉会话，不用再放弃。
        self.finished = true;
        let reply = self.adb.exec_reply(&format!("cmd package install-commit {}", self.id))?;
        if reply.starts_with("Success") {
            Ok(())
        } else if reply.is_empty() {
            Err(Error::InstallFailed("设备没有给出结果就断开了".into()))
        } else {
            Err(Error::InstallFailed(reply))
        }
    }
}

impl Drop for InstallSession<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.adb.exec_reply(&format!("cmd package install-abandon {}", self.id));
        }
    }
}

/// 在 `path` 所在的目录里新建一个独占的临时文件（同一目录才能直接改名替换）。
fn create_temp_beside(path: &Path) -> io::Result<(File, PathBuf)> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} 不是文件路径", path.display())))?;
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    for n in 0u32.. {
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(".{}-{n}.part", std::process::id()));
        let temp = dir.join(temp_name);
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// 把一个参数包成设备上的 shell 不会再拆分或展开的形式。
pub(crate) fn quote(arg: &str) -> String {
    let plain = !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn sync_request(out: &mut dyn Write, id: &[u8; 4], body: &[u8]) -> io::Result<()> {
    const INLINE: usize = 1024;
    let mut buf = [0u8; 8 + INLINE];
    buf[..4].copy_from_slice(id);
    buf[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    if body.len() <= INLINE {
        // 短请求一次写出：直接写在流上时，每次写入都是一个要等确认的数据包。
        buf[8..8 + body.len()].copy_from_slice(body);
        out.write_all(&buf[..8 + body.len()])
    } else {
        out.write_all(&buf[..8])?;
        out.write_all(body)
    }
}

fn sync_header(stream: &mut AdbStream) -> Result<([u8; 4], u32)> {
    let mut header = [0u8; 8];
    if read_full(stream, &mut header)? != 8 {
        return Err(Error::Sync("设备中途断开".into()));
    }
    Ok((header[..4].try_into().unwrap(), u32::from_le_bytes(header[4..].try_into().unwrap())))
}

fn sync_failure(stream: &mut AdbStream, len: u32) -> Error {
    let mut message = vec![0u8; len.min(4096) as usize];
    let n = read_full(stream, &mut message).unwrap_or(0);
    Error::Sync(String::from_utf8_lossy(&message[..n]).into_owned())
}

impl Adb {
    /// 在设备上执行一条 shell 命令并等它结束。
    pub fn shell(&self, command: &str) -> Result<ShellOutput> {
        let mut output = ShellOutput::default();
        output.exit_code = self.shell_streaming(command, &mut |chunk| match chunk {
            ShellChunk::Stdout(data) => output.stdout.extend_from_slice(data),
            ShellChunk::Stderr(data) => output.stderr.extend_from_slice(data),
        })?;
        Ok(output)
    }

    /// 执行一条 shell 命令，输出一到就交给 `on_output`（看日志这类不会自己结束的命令用它）。
    /// 返回退出码。
    pub fn shell_streaming(&self, command: &str, on_output: &mut dyn FnMut(ShellChunk<'_>)) -> Result<Option<i32>> {
        if !self.info().features.contains("shell_v2") {
            // 老设备：只有一路原始输出，没有退出码。
            let mut stream = self.open(&format!("exec:{command}"))?;
            let mut buf = vec![0u8; 64 << 10];
            loop {
                match stream.read(&mut buf)? {
                    0 => return Ok(None),
                    n => on_output(ShellChunk::Stdout(&buf[..n])),
                }
            }
        }
        // raw：不要终端，输出原样返回（否则换行会被改成 \r\n）。
        let mut stream = self.open(&format!("shell,v2,raw:{command}"))?;
        let mut payload = Vec::new();
        let mut exit_code = None;
        loop {
            // 每个分组：1 字节类型 + 4 字节长度 + 内容。分组和底层数据包的边界互不相干。
            let mut header = [0u8; 5];
            match read_full(&mut stream, &mut header)? {
                0 => return Ok(exit_code),
                5 => {}
                _ => return Err(Error::Protocol("shell 输出在分组中间断了".into())),
            }
            let len = u32::from_le_bytes(header[1..].try_into().unwrap()) as usize;
            if len > 16 << 20 {
                return Err(Error::Protocol(format!("shell 分组长度 {len} 不合理")));
            }
            payload.resize(len, 0);
            if read_full(&mut stream, &mut payload)? != len {
                return Err(Error::Protocol("shell 输出在分组中间断了".into()));
            }
            match header[0] {
                1 => on_output(ShellChunk::Stdout(&payload)),
                2 => on_output(ShellChunk::Stderr(&payload)),
                3 => exit_code = payload.first().map(|&code| code as i32),
                _ => {}
            }
        }
    }

    /// 安装一个 APK。`size` 必须是 `apk` 能读出的确切字节数；`options` 是传给
    /// `pm install` 的额外选项，例如 `["-r"]`（覆盖安装）、`["-g"]`（授予全部权限）。
    pub fn install(&self, apk: &mut dyn Read, size: u64, options: &[&str]) -> Result<()> {
        let mut command = String::from("exec:cmd package install");
        for option in options {
            command.push(' ');
            command.push_str(&quote(option));
        }
        command.push_str(&format!(" -S {size}"));
        let mut stream = self.open(&command)?;
        let reply = send_sized(&mut stream, apk, size)?;
        if reply.starts_with("Success") {
            Ok(())
        } else {
            Err(Error::InstallFailed(reply))
        }
    }

    /// 开始一次分包安装（拆成好几个 APK 的应用，要在同一个会话里一起装）：用 [`InstallSession::write`]
    /// 把每个 APK 写进去，再 [`InstallSession::commit`]。`total_size` 是全部 APK 的字节数（安卓据此先查空间）。
    pub fn install_session(&self, options: &[&str], total_size: u64) -> Result<InstallSession<'_>> {
        let mut command = String::from("cmd package install-create");
        for option in options {
            command.push(' ');
            command.push_str(&quote(option));
        }
        command.push_str(&format!(" -S {total_size}"));
        let reply = self.exec_reply(&command)?;
        // 「Success: created install session [1234]」
        let id = reply
            .strip_prefix("Success")
            .and_then(|rest| rest.split_once('[')?.1.split_once(']'))
            .and_then(|(id, _)| id.parse::<u32>().ok())
            .ok_or_else(|| Error::InstallFailed(reply.clone()))?;
        Ok(InstallSession { adb: self, id, finished: false })
    }

    /// 跑一条 `exec:` 命令，返回它的全部输出（去掉首尾空白）。
    fn exec_reply(&self, command: &str) -> Result<String> {
        let mut stream = self.open(&format!("exec:{command}"))?;
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply)?;
        Ok(String::from_utf8_lossy(&reply).trim().to_string())
    }

    /// 把数据写成设备上的文件 `remote_path`。`mode` 是权限位（如 `0o644`），`mtime` 是修改时间（Unix 秒）。
    /// 返回传了多少字节。
    pub fn push(&self, src: &mut dyn Read, remote_path: &str, mode: u32, mtime: u32) -> Result<u64> {
        let mut stream = self.open("sync:")?;
        let total = {
            // 多个数据块攒成一个数据包再发，减少等确认的次数。
            let mut out = BufWriter::with_capacity(stream.max_payload(), &mut stream);
            // 文件类型位必须带上，设备据此创建普通文件。
            let spec = format!("{remote_path},{}", 0o100000 | (mode & 0o7777));
            sync_request(&mut out, b"SEND", spec.as_bytes())?;
            let mut buf = vec![0u8; SYNC_DATA_MAX];
            let mut total = 0u64;
            loop {
                let n = read_full(src, &mut buf)?;
                if n == 0 {
                    break;
                }
                sync_request(&mut out, b"DATA", &buf[..n])?;
                total += n as u64;
            }
            out.write_all(b"DONE")?;
            out.write_all(&mtime.to_le_bytes())?;
            out.flush()?;
            total
        };
        let (id, len) = sync_header(&mut stream)?;
        let result = match &id {
            b"OKAY" => Ok(total),
            b"FAIL" => Err(sync_failure(&mut stream, len)),
            other => Err(Error::Sync(format!("意外的应答 {:?}", String::from_utf8_lossy(other)))),
        };
        let _ = sync_request(&mut stream, b"QUIT", &[]);
        result
    }

    /// 和 [`Adb::push`] 一样，但先传到同一目录下的临时名字（`.<文件名>.peregrine-part`），传完再改名成
    /// `remote_path`：中途失败时原来的同名文件不动，也不会在那里留下半个文件（游戏按名字找数据包，
    /// 半个包比没有更糟）。临时文件的名字是固定的，失败后没删掉的（比如连接断了）下次照样覆盖。
    pub fn push_replacing(&self, src: &mut dyn Read, remote_path: &str, mode: u32, mtime: u32) -> Result<u64> {
        let (dir, name) = remote_path.rsplit_once('/').unwrap_or((".", remote_path));
        if name.is_empty() {
            return Err(Error::Sync(format!("{remote_path} 不是文件路径")));
        }
        let staging = format!("{dir}/.{name}.peregrine-part");
        let result = self.push(src, &staging, mode, mtime).and_then(|bytes| {
            let moved = self.shell(&format!("mv -f {} {}", quote(&staging), quote(remote_path)))?;
            match moved.exit_code {
                Some(0) | None => Ok(bytes),
                Some(code) => Err(Error::Sync(format!(
                    "传完了，但改名成 {remote_path} 失败（{code}）：{}",
                    String::from_utf8_lossy(&moved.stderr).trim()
                ))),
            }
        });
        if result.is_err() {
            let _ = self.shell(&format!("rm -f {}", quote(&staging)));
        }
        result
    }

    /// 把设备上的 `remote_path` 取回成本机的文件 `local`：先收进同一目录下的临时文件，全部收完、
    /// 落了盘才改名成 `local`。中途失败（设备上没有这个文件、连接断了、本机磁盘满了）时 `local`
    /// 原来的内容不动，也不留下临时文件。返回传了多少字节。
    pub fn pull_to_file(&self, remote_path: &str, local: &Path) -> Result<u64> {
        self.pull_to_file_with_progress(remote_path, local, &mut |_| {})
    }

    /// 同 [`Adb::pull_to_file`]，每收到一块数据就用已经收了多少字节调一次 `progress`。
    pub fn pull_to_file_with_progress(
        &self,
        remote_path: &str,
        local: &Path,
        progress: &mut dyn FnMut(u64),
    ) -> Result<u64> {
        struct Counting<'a> {
            file: File,
            done: u64,
            progress: &'a mut dyn FnMut(u64),
        }
        impl Write for Counting<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let n = self.file.write(buf)?;
                self.done += n as u64;
                (self.progress)(self.done);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.file.flush()
            }
        }
        let (file, temp) = create_temp_beside(local)?;
        let mut sink = Counting { file, done: 0, progress };
        let result = self.pull(remote_path, &mut sink).and_then(|bytes| {
            sink.file.sync_all()?;
            Ok(bytes)
        });
        drop(sink);
        let result = result.and_then(|bytes| {
            std::fs::rename(&temp, local)?;
            Ok(bytes)
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }

    /// 把设备上的文件 `remote_path` 读出来写进 `dst`。返回传了多少字节。
    pub fn pull(&self, remote_path: &str, dst: &mut dyn Write) -> Result<u64> {
        let mut stream = self.open("sync:")?;
        sync_request(&mut stream, b"RECV", remote_path.as_bytes())?;
        let mut buf = vec![0u8; SYNC_DATA_MAX];
        let mut total = 0u64;
        let result = loop {
            let (id, len) = sync_header(&mut stream)?;
            match &id {
                b"DATA" => {
                    let len = len as usize;
                    if len > SYNC_DATA_MAX {
                        break Err(Error::Sync(format!("数据块 {len} 字节，超过协议上限")));
                    }
                    if read_full(&mut stream, &mut buf[..len])? != len {
                        break Err(Error::Sync("设备中途断开".into()));
                    }
                    dst.write_all(&buf[..len])?;
                    total += len as u64;
                }
                b"DONE" => break Ok(total),
                b"FAIL" => break Err(sync_failure(&mut stream, len)),
                other => break Err(Error::Sync(format!("意外的应答 {:?}", String::from_utf8_lossy(other)))),
            }
        };
        let _ = sync_request(&mut stream, b"QUIT", &[]);
        result
    }
}

#[cfg(test)]
mod quote_tests {
    use super::quote;

    #[test]
    fn arguments_survive_the_device_shell() {
        assert_eq!(quote("-r"), "-r");
        assert_eq!(quote("--user=0"), "--user=0");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("x; rm -rf /"), "'x; rm -rf /'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
    }
}
