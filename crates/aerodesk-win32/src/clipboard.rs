use crate::capture::clipboard::ClipboardImage;
use std::ffi::c_void;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WS_POPUP,
};

type Block = *mut c_void;
const CF_DIB: u32 = 8;
const GMEM_MOVEABLE: u32 = 2;

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(window: *mut c_void) -> i32;
    fn EmptyClipboard() -> i32;
    fn CloseClipboard() -> i32;
    fn SetClipboardData(format: u32, data: Block) -> Block;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(flags: u32, size: usize) -> Block;
    fn GlobalLock(memory: Block) -> Block;
    fn GlobalUnlock(memory: Block) -> i32;
    fn GlobalFree(memory: Block) -> Block;
}

struct Memory(Block);

impl Drop for Memory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

impl Memory {
    fn prepare(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() {
            return Err("复制内容为空".into());
        }
        let memory = Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) });
        if memory.0.is_null() {
            return Err("无法分配剪贴板内存".into());
        }
        let destination = unsafe { GlobalLock(memory.0) };
        if destination.is_null() {
            return Err("无法锁定剪贴板内存".into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination.cast(), bytes.len());
            GlobalUnlock(memory.0);
        }
        Ok(memory)
    }

    fn publish(mut self, format: u32) -> Result<(), String> {
        if unsafe { SetClipboardData(format, self.0) }.is_null() {
            return Err(format!(
                "剪贴板未接受格式 {format}，内容可能已改变，请勿自动粘贴"
            ));
        }
        self.0 = std::ptr::null_mut();
        Ok(())
    }
}

struct ClipboardWindow(HWND);

impl Drop for ClipboardWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

struct Opened;

impl Drop for Opened {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn format(name: PCWSTR) -> Result<u32, String> {
    let value = unsafe { RegisterClipboardFormatW(name.0) };
    if value == 0 {
        Err("无法登记图片格式，剪贴板未修改".into())
    } else {
        Ok(value)
    }
}

pub(crate) fn put_image(image: ClipboardImage, allowed: impl Fn() -> bool) -> Result<(), String> {
    if !allowed() {
        return Err("stale_ref:控制已结束，未复制图片".into());
    }
    let png_format = format(w!("PNG"))?;
    let local_format = format(w!("CanUploadToCloudClipboard"))?;
    let history_format = format(w!("CanIncludeInClipboardHistory"))?;
    let png = Memory::prepare(&image.png)?;
    let dib = Memory::prepare(&image.dib)?;
    drop(image);
    let no_cloud = Memory::prepare(&0u32.to_le_bytes())?;
    let no_history = Memory::prepare(&0u32.to_le_bytes())?;
    let owner = ClipboardWindow(
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .map_err(|err| format!("未能准备剪贴板：{err}"))?,
    );
    for attempt in 0..=4 {
        if !allowed() {
            return Err("stale_ref:等待剪贴板时控制或目标已变，未修改剪贴板".into());
        }
        if unsafe { OpenClipboard(owner.0 .0) } != 0 {
            break;
        }
        if attempt == 4 {
            return Err("busy:剪贴板正被使用，未修改".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    let _opened = Opened;
    if !allowed() {
        return Err("stale_ref:复制前控制或目标已变，未修改剪贴板".into());
    }
    if unsafe { EmptyClipboard() } == 0 {
        return Err("无法取得剪贴板，未写入图片".into());
    }
    no_cloud.publish(local_format)?;
    no_history.publish(history_format)?;
    png.publish(png_format)?;
    dib.publish(CF_DIB)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_copy_never_even_opens_the_clipboard() {
        let image = ClipboardImage {
            png: Vec::new(),
            dib: Vec::new(),
        };
        let error = put_image(image, || false).unwrap_err();
        assert!(error.starts_with("stale_ref:"));
    }
}
