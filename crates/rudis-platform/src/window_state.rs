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
const MIN_VISIBLE_OVERLAP_PX: i64 = 50;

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

    /// Sanitizes window dimensions and coordinates, clearing `(x, y)` when
    /// `monitors` is non-empty and the window does not overlap any monitor by
    /// at least `50x50` pixels.
    ///
    /// Each monitor entry is `(x, y, width, height)` in virtual screen coordinates.
    pub fn sanitized_for_monitors(&self, monitors: &[(i32, i32, u32, u32)]) -> Self {
        let mut state = self.clone().sanitized();
        if monitors.is_empty() {
            return state;
        }
        let (Some(win_x), Some(win_y)) = (state.x, state.y) else {
            return state;
        };

        let win_left = i64::from(win_x);
        let win_top = i64::from(win_y);
        let win_right = win_left + i64::from(state.width);
        let win_bottom = win_top + i64::from(state.height);

        let visible_on_any = monitors.iter().any(|&(mon_x, mon_y, mon_w, mon_h)| {
            if mon_w == 0 || mon_h == 0 {
                return false;
            }
            let mon_left = i64::from(mon_x);
            let mon_top = i64::from(mon_y);
            let mon_right = mon_left + i64::from(mon_w);
            let mon_bottom = mon_top + i64::from(mon_h);

            let overlap_w = win_right.min(mon_right) - win_left.max(mon_left);
            let overlap_h = win_bottom.min(mon_bottom) - win_top.max(mon_top);
            overlap_w >= MIN_VISIBLE_OVERLAP_PX && overlap_h >= MIN_VISIBLE_OVERLAP_PX
        });

        if !visible_on_any {
            state.x = None;
            state.y = None;
        }
        state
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

    #[test]
    fn sanitized_for_monitors_validates_visibility_across_layouts() {
        let single = [(0, 0, 1920, 1080)];
        let dual_right = [(0, 0, 1920, 1080), (1920, 0, 1920, 1080)];
        let dual_left = [(-1920, 0, 1920, 1080), (0, 0, 1920, 1080)];

        struct MonitorCase<'a> {
            label: &'a str,
            input: WindowState,
            monitors: &'a [(i32, i32, u32, u32)],
            expected_pos: Option<(i32, i32)>,
        }

        let cases = [
            MonitorCase {
                label: "off-screen right on single monitor resets position",
                input: WindowState {
                    x: Some(4000),
                    y: Some(300),
                    width: 1200,
                    height: 800,
                    maximized: false,
                },
                monitors: &single,
                expected_pos: None,
            },
            MonitorCase {
                label: "barely peeking corner (<50px) resets position",
                input: WindowState {
                    x: Some(1900),
                    y: Some(1060),
                    width: 1200,
                    height: 800,
                    maximized: false,
                },
                monitors: &single,
                expected_pos: None,
            },
            MonitorCase {
                label: "second monitor to the right is preserved",
                input: WindowState {
                    x: Some(2000),
                    y: Some(100),
                    width: 1200,
                    height: 800,
                    maximized: false,
                },
                monitors: &dual_right,
                expected_pos: Some((2000, 100)),
            },
            MonitorCase {
                label: "negative coordinates on left monitor are preserved",
                input: WindowState {
                    x: Some(-1800),
                    y: Some(100),
                    width: 1200,
                    height: 800,
                    maximized: false,
                },
                monitors: &dual_left,
                expected_pos: Some((-1800, 100)),
            },
            MonitorCase {
                label: "empty monitor list matches sanitized()",
                input: WindowState {
                    x: Some(4000),
                    y: Some(300),
                    width: 1200,
                    height: 800,
                    maximized: true,
                },
                monitors: &[],
                expected_pos: Some((4000, 300)),
            },
        ];

        for case in &cases {
            let result = case.input.sanitized_for_monitors(case.monitors);
            let sanitized = case.input.clone().sanitized();
            assert_eq!(result.width, sanitized.width, "{}: width", case.label);
            assert_eq!(result.height, sanitized.height, "{}: height", case.label);
            assert_eq!(
                result.maximized, sanitized.maximized,
                "{}: maximized",
                case.label
            );
            assert_eq!(
                (result.x, result.y),
                case.expected_pos
                    .map_or((None, None), |(x, y)| (Some(x), Some(y))),
                "{}: position",
                case.label
            );
            if case.monitors.is_empty() {
                assert_eq!(result, sanitized, "{}: empty monitors", case.label);
            }
        }
    }
}
