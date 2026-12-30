use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

const WINDOW_STATE_FILE: &str = "window_state.json";
const MIN_WINDOW_WIDTH: u32 = 480;
const MAX_WINDOW_WIDTH: u32 = 16384;
const MIN_WINDOW_HEIGHT: u32 = 360;
const MAX_WINDOW_HEIGHT: u32 = 16384;
const MIN_VALID_COORD: i32 = -16000;
const MAX_VALID_COORD: i32 = 65536;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct WindowState {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

impl WindowState {
    pub fn sanitized(mut self) -> Self {
        self.width = self.width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH);
        self.height = self.height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT);
        let coords_valid = matches!(
            (self.x, self.y),
            (Some(x), Some(y))
                if x > MIN_VALID_COORD
                    && y > MIN_VALID_COORD
                    && x < MAX_VALID_COORD
                    && y < MAX_VALID_COORD
        );
        if !coords_valid {
            self.x = None;
            self.y = None;
        }
        self
    }
}

pub fn load_window_state(state_dir: &Path) -> Option<WindowState> {
    let path = state_dir.join(WINDOW_STATE_FILE);
    let bytes = fs::read(&path).ok()?;
    let state: WindowState = serde_json::from_slice(&bytes).ok()?;
    Some(state.sanitized())
}

pub fn save_window_state(state_dir: &Path, state: &WindowState) -> io::Result<()> {
    let sanitized = state.clone().sanitized();
    let json = serde_json::to_vec_pretty(&sanitized)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let path = state_dir.join(WINDOW_STATE_FILE);
    crate::atomic_write(&path, &json)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{WindowState, load_window_state, save_window_state};

    fn unique_test_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "rudis-window-state-{label}-{}",
            crate::next_operation_id()
        ))
    }

    #[test]
    fn round_trip_save_and_load() {
        let dir = unique_test_dir("roundtrip");
        let state = WindowState {
            x: Some(120),
            y: Some(80),
            width: 1440,
            height: 900,
            maximized: true,
        };
        save_window_state(&dir, &state).expect("save_window_state should succeed");
        let loaded = load_window_state(&dir).expect("load_window_state should return saved state");
        assert_eq!(loaded, state);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_json_returns_none() {
        let dir = unique_test_dir("corrupt");
        crate::atomic_write(&dir.join("window_state.json"), b"{not valid json")
            .expect("atomic_write should create corrupt fixture");
        assert_eq!(load_window_state(&dir), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_minimized_coords_and_out_of_range_size() {
        let minimized = WindowState {
            x: Some(-32000),
            y: Some(-32000),
            width: 100,
            height: 50,
            maximized: false,
        };
        assert_eq!(
            minimized.sanitized(),
            WindowState {
                x: None,
                y: None,
                width: 480,
                height: 360,
                maximized: false,
            }
        );

        let oversized = WindowState {
            x: Some(-16000),
            y: Some(200),
            width: 99999,
            height: 99999,
            maximized: true,
        };
        assert_eq!(
            oversized.sanitized(),
            WindowState {
                x: None,
                y: None,
                width: 16384,
                height: 16384,
                maximized: true,
            }
        );
    }
}
