//! The monitors of this device, by names people know them by.

use super::super::input;
use crate::screen::Monitor;
use windows_sys::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
        QueryDisplayConfig,
    },
    Foundation::LUID,
};

/// All monitors, from left to right.
pub fn monitors() -> Vec<Monitor> {
    let known = descriptions();
    let mut monitors: Vec<_> = input::monitors()
        .into_iter()
        .map(|(area, source)| {
            let known = known.iter().find(|d| d.source == source);
            // The name of the connection has to do if the monitor has no name.
            let id = known.map(|d| d.path.clone()).filter(|p| !p.is_empty());
            let model = known.map_or("", |d| d.model.as_str());
            let model = if model.is_empty() { "Screen" } else { model };
            Monitor {
                id: id.unwrap_or(source),
                name: format!("{model}, {} × {}", area.w, area.h),
                area,
            }
        })
        .collect();
    monitors.sort_by_key(|m| (m.area.x, m.area.y));
    if monitors.len() > 1 {
        for (i, monitor) in monitors.iter_mut().enumerate() {
            monitor.name = format!("{}. {}", i + 1, monitor.name);
        }
    }
    monitors
}

struct Description {
    /// The connection, like `\\.\DISPLAY1`.
    source: String,
    /// Identifies the monitor, wherever it is in the arrangement.
    path: String,
    model: String,
}

fn descriptions() -> Vec<Description> {
    unsafe {
        let (mut paths, mut modes) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) != 0 {
            return vec![];
        }
        let mut path: Vec<DISPLAYCONFIG_PATH_INFO> = vec![std::mem::zeroed(); paths as usize];
        let mut mode: Vec<DISPLAYCONFIG_MODE_INFO> = vec![std::mem::zeroed(); modes as usize];
        let found = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path.as_mut_ptr(),
            &mut modes,
            mode.as_mut_ptr(),
            std::ptr::null_mut(),
        );
        if found != 0 {
            return vec![];
        }
        path.truncate(paths as usize);
        path.iter()
            .filter_map(|path| {
                let (from, to) = (path.sourceInfo, path.targetInfo);
                let mut source: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
                let kind = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
                source.header = header(kind, size_of_val(&source), from.adapterId, from.id);
                let mut target: DISPLAYCONFIG_TARGET_DEVICE_NAME = std::mem::zeroed();
                let kind = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
                target.header = header(kind, size_of_val(&target), to.adapterId, to.id);
                let done = DisplayConfigGetDeviceInfo(&mut source.header) == 0
                    && DisplayConfigGetDeviceInfo(&mut target.header) == 0;
                done.then(|| Description {
                    source: text(&source.viewGdiDeviceName),
                    path: text(&target.monitorDevicePath),
                    model: text(&target.monitorFriendlyDeviceName),
                })
            })
            .collect()
    }
}

fn header(kind: i32, size: usize, adapter: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size as u32,
        adapterId: adapter,
        id,
    }
}

/// The text in a fixed-size, zero-terminated field.
pub fn text(field: &[u16]) -> String {
    let len = field.iter().position(|c| *c == 0).unwrap_or(field.len());
    String::from_utf16_lossy(&field[..len])
}
