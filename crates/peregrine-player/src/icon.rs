//! 窗口图标（Windows 的标题栏和任务栏；macOS 上程序坞的图标来自 `Peregrine.app` 里的 icns，这里不起作用）。
//! 图由 `tools/make-icon` 画好，编进程序里。

use winit::window::Icon;

const PNG: &[u8] = include_bytes!("../../../assets/icon/window-64.png");

pub fn window_icon() -> Option<Icon> {
    let decoded = (|| -> Result<Icon, Box<dyn std::error::Error>> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(PNG));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder.read_info()?;
        let mut rgba = vec![0; reader.output_buffer_size().ok_or("图标太大")?];
        let info = reader.next_frame(&mut rgba)?;
        rgba.truncate(info.buffer_size());
        Ok(Icon::from_rgba(rgba, info.width, info.height)?)
    })();
    decoded.inspect_err(|e| log::warn!("窗口图标解不开：{e}")).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_icon_decodes() {
        assert!(super::window_icon().is_some());
    }
}
