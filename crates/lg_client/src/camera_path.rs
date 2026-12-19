//! Deterministic camera paths and frame captures for measuring the renderer while the
//! camera moves (`LIGHTGO_CAMERA_PATH`, `LIGHTGO_CAPTURE*`). A debug hook: it replaces
//! the player's camera, never the simulation.
//!
//! Why not just hold a key (`LIGHTGO_AUTO_STRAFE`)? Player movement depends on the frame
//! times (acceleration, friction, how many 64 Hz ticks fit in a frame), and saving a
//! screenshot stalls a frame. A path that is a pure function of the *rendered frame
//! number* (at a nominal 60 frames per second) gives the very same camera at the very
//! same frame in every run, however fast the machine is and whatever the capture costs.
//! So two runs can be compared pixel by pixel: the moving camera against a *reference*
//! that holds each captured pose until the denoiser and the TAA have converged
//! (`LIGHTGO_CAPTURE_HOLD`). The difference between the two is the noise (and lag) that
//! motion adds. See `docs/learn/19-rt-reflections.md`, "Noise while moving".
//!
//! ```text
//! LIGHTGO_CAMERA_PATH="strafe pos=-3.5,1.65,-1 yaw=50 pitch=-5 speed=4 amp=0.6"
//! LIGHTGO_CAPTURE=target/screenshots/run  LIGHTGO_CAPTURE_FRAMES=120:30
//! LIGHTGO_CAPTURE_HOLD=48     # reference run: each pose held 48 frames before capture
//! ```
//!
//! Kinds: `still` (stand at `pos`), `strafe` (slide left/right along the camera's right
//! axis, `amp` meters each way, at `speed` m/s), `walk` (the same along the view
//! direction, flattened onto the floor). `yaw`/`pitch` in degrees (yaw 0 looks along -Z,
//! like the player). The client exits after the last capture.

use std::path::PathBuf;

use lg_math::{Quat, Transform, Vec3};

/// Nominal frame rate of a path: frame `n` is at `n / PATH_FPS` seconds of path time.
pub const PATH_FPS: f32 = 60.0;

/// How the camera moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Still,
    Strafe,
    Walk,
}

/// A scripted camera: start pose, motion kind, speed and range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraPath {
    pub kind: PathKind,
    /// Eye position at path time 0 (and the middle of the motion).
    pub pos: Vec3,
    pub yaw_deg: f32,
    pub pitch_deg: f32,
    /// Meters per second along the path.
    pub speed: f32,
    /// How far (meters) the camera goes each way from `pos`.
    pub amp: f32,
}

impl CameraPath {
    /// Parse `"<kind> key=value ..."` (keys: pos=x,y,z yaw pitch speed amp).
    ///
    /// # Errors
    /// An unknown kind or key, or a malformed number.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut words = spec.split_whitespace();
        let kind = match words.next().unwrap_or("") {
            "still" => PathKind::Still,
            "strafe" => PathKind::Strafe,
            "walk" => PathKind::Walk,
            other => return Err(format!("unknown path kind {other:?} (still, strafe, walk)")),
        };
        let mut path = Self {
            kind,
            pos: Vec3::new(0.0, 1.65, 3.0),
            yaw_deg: 0.0,
            pitch_deg: 0.0,
            speed: 4.0,
            amp: 0.6,
        };
        let number = |k: &str, v: &str| -> Result<f32, String> {
            v.trim()
                .parse::<f32>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("{k}: not a number: {v:?}"))
        };
        for word in words {
            let (k, v) = word
                .split_once('=')
                .ok_or_else(|| format!("expected key=value, got {word:?}"))?;
            match k {
                "pos" => {
                    let xyz: Vec<f32> = v
                        .split(',')
                        .map(|c| number(k, c))
                        .collect::<Result<_, _>>()?;
                    let [x, y, z] = xyz[..] else {
                        return Err(format!("pos needs x,y,z, got {v:?}"));
                    };
                    path.pos = Vec3::new(x, y, z);
                }
                "yaw" => path.yaw_deg = number(k, v)?,
                "pitch" => path.pitch_deg = number(k, v)?,
                "speed" => path.speed = number(k, v)?.max(0.0),
                "amp" => path.amp = number(k, v)?.max(0.0),
                _ => return Err(format!("unknown key {k:?} (pos, yaw, pitch, speed, amp)")),
            }
        }
        Ok(path)
    }

    /// Signed offset along the motion axis at path time `t` seconds: a triangle wave
    /// between `-amp` and `+amp` moving at a constant `speed` (it starts at 0 going +),
    /// so the camera speed is the same at every captured frame except the turnarounds.
    #[must_use]
    pub fn offset(&self, t: f32) -> f32 {
        if self.amp <= 0.0 || self.speed <= 0.0 {
            return 0.0;
        }
        // One period = 4 amp of travel: 0 -> +amp -> 0 -> -amp -> 0.
        let s = (self.speed * t / self.amp).rem_euclid(4.0);
        let tri = if s < 1.0 {
            s
        } else if s < 3.0 {
            2.0 - s
        } else {
            s - 4.0
        };
        tri * self.amp
    }

    /// The camera at rendered frame `frame`.
    #[must_use]
    pub fn camera(&self, frame: u64) -> Transform {
        let yaw = self.yaw_deg.to_radians();
        let rotation =
            Quat::from_rotation_y(yaw) * Quat::from_rotation_x(self.pitch_deg.to_radians());
        let axis = match self.kind {
            PathKind::Still => Vec3::ZERO,
            // The camera's right axis (+X rotated by yaw), level with the floor.
            PathKind::Strafe => Quat::from_rotation_y(yaw) * Vec3::X,
            // Forward is -Z rotated by yaw (flattened: walking does not climb).
            PathKind::Walk => Quat::from_rotation_y(yaw) * Vec3::NEG_Z,
        };
        let t = frame as f32 / PATH_FPS;
        Transform {
            translation: self.pos + axis * self.offset(t),
            rotation,
            scale: Vec3::ONE,
        }
    }
}

/// Which frames to save as PNGs, and how.
#[derive(Debug, Clone, PartialEq)]
pub struct Capture {
    pub dir: PathBuf,
    /// First path frame captured.
    pub start: u64,
    /// Number of captures.
    pub count: u64,
    /// 0: capture `start..start + count` as the camera moves. n > 0 (reference run):
    /// capture `i` holds the pose of path frame `start + i` for n rendered frames and is
    /// taken at the last of them (a converged image of the same pose).
    pub hold: u64,
}

/// What to do at one rendered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// Path frame whose pose to show.
    pub path_frame: u64,
    /// Save this frame as capture number `Some(i)`.
    pub capture: Option<u64>,
    /// The last capture was taken: exit after this frame.
    pub done: bool,
}

impl Capture {
    /// `LIGHTGO_CAPTURE`, `LIGHTGO_CAPTURE_FRAMES=start:count` (default 120:30),
    /// `LIGHTGO_CAPTURE_HOLD=n` (default 0). `None` without `LIGHTGO_CAPTURE`.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("LIGHTGO_CAPTURE")?);
        let (start, count) = std::env::var("LIGHTGO_CAPTURE_FRAMES")
            .ok()
            .and_then(|v| {
                let (a, b) = v.split_once(':')?;
                Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
            })
            .unwrap_or((120, 30));
        let hold = std::env::var("LIGHTGO_CAPTURE_HOLD")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        Some(Self {
            dir,
            start,
            count,
            hold,
        })
    }

    /// The plan for rendered frame `frame` (0 = the first frame rendered).
    #[must_use]
    pub fn step(&self, frame: u64) -> Step {
        if self.hold == 0 {
            let i = frame.checked_sub(self.start).filter(|&i| i < self.count);
            return Step {
                path_frame: frame,
                capture: i,
                done: i == Some(self.count.saturating_sub(1)),
            };
        }
        let i = (frame / self.hold).min(self.count.saturating_sub(1));
        let last = frame % self.hold == self.hold - 1;
        Step {
            path_frame: self.start + i,
            capture: (last && frame / self.hold < self.count).then_some(i),
            done: last && frame / self.hold + 1 == self.count,
        }
    }

    /// File name of capture `i`.
    #[must_use]
    pub fn file(&self, i: u64) -> PathBuf {
        self.dir.join(format!("frame_{i:03}.png"))
    }
}

/// `LIGHTGO_CAMERA_PATH` + `LIGHTGO_CAPTURE*`, and the rendered-frame counter.
#[derive(Debug, Default)]
pub struct CameraScript {
    pub path: Option<CameraPath>,
    pub capture: Option<Capture>,
    frame: u64,
}

impl CameraScript {
    /// Read the environment (warns about a malformed path).
    #[must_use]
    pub fn from_env() -> Self {
        let path = std::env::var("LIGHTGO_CAMERA_PATH").ok().and_then(|spec| {
            CameraPath::parse(&spec)
                .inspect_err(|e| log::warn!("LIGHTGO_CAMERA_PATH={spec:?}: {e}"))
                .ok()
        });
        let capture = Capture::from_env();
        if let Some(c) = &capture
            && let Err(e) = std::fs::create_dir_all(&c.dir)
        {
            log::warn!("LIGHTGO_CAPTURE: cannot create {}: {e}", c.dir.display());
        }
        Self {
            path,
            capture,
            frame: 0,
        }
    }

    /// Anything scripted at all?
    #[must_use]
    pub fn active(&self) -> bool {
        self.path.is_some() || self.capture.is_some()
    }

    /// Advance one rendered frame: the camera to use (if a path is set), the file to
    /// save this frame to (if any), and whether this was the last capture.
    pub fn next(&mut self) -> (Option<Transform>, Option<PathBuf>, bool) {
        let frame = self.frame;
        self.frame += 1;
        let step = self.capture.as_ref().map_or(
            Step {
                path_frame: frame,
                capture: None,
                done: false,
            },
            |c| c.step(frame),
        );
        let camera = self.path.map(|p| p.camera(step.path_frame));
        let file = step
            .capture
            .and_then(|i| self.capture.as_ref().map(|c| c.file(i)));
        (camera, file, step.done)
    }

    /// Render-clock seconds for this frame's decorations (pickups): frame-based, so
    /// scripted runs see the same animation phase in every run.
    #[must_use]
    pub fn render_time(&self) -> f32 {
        self.frame as f32 / PATH_FPS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_specs() {
        let p = CameraPath::parse("strafe pos=1,2,3 yaw=90 pitch=-5 speed=2 amp=0.5").unwrap();
        assert_eq!(p.kind, PathKind::Strafe);
        assert_eq!(p.pos, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(
            (p.yaw_deg, p.pitch_deg, p.speed, p.amp),
            (90.0, -5.0, 2.0, 0.5)
        );
        assert_eq!(CameraPath::parse("still").unwrap().kind, PathKind::Still);
        assert!(CameraPath::parse("fly").is_err());
        assert!(CameraPath::parse("walk pos=1,2").is_err());
        assert!(CameraPath::parse("walk speed=fast").is_err());
        assert!(CameraPath::parse("walk color=red").is_err());
    }

    #[test]
    fn triangle_wave_moves_at_constant_speed() {
        let p = CameraPath::parse("strafe speed=3 amp=0.6").unwrap();
        assert_eq!(p.offset(0.0), 0.0);
        assert!((p.offset(0.1) - 0.3).abs() < 1e-5);
        assert!((p.offset(0.2) - 0.6).abs() < 1e-5); // turnaround
        assert!((p.offset(0.3) - 0.3).abs() < 1e-5);
        assert!((p.offset(0.6) + 0.6).abs() < 1e-5);
        assert!((p.offset(0.8)).abs() < 1e-5); // one period = 4 amp / speed
        // Speed between frames away from turnarounds.
        let step = (p.offset(0.05 + 1.0 / PATH_FPS) - p.offset(0.05)) * PATH_FPS;
        assert!((step - 3.0).abs() < 1e-3);
    }

    #[test]
    fn strafe_moves_along_the_right_axis() {
        let p = CameraPath::parse("strafe pos=0,1.65,0 yaw=0 speed=6 amp=1").unwrap();
        let c = p.camera(6); // 0.1 s -> 0.6 m
        assert!((c.translation - Vec3::new(0.6, 1.65, 0.0)).length() < 1e-4);
        // Looks along -Z at yaw 0.
        assert!((c.rotation * Vec3::NEG_Z - Vec3::NEG_Z).length() < 1e-5);
        let w = CameraPath::parse("walk pos=0,1.65,0 yaw=90 speed=6 amp=1").unwrap();
        // Yaw 90: forward is -X.
        assert!((w.camera(6).translation - Vec3::new(-0.6, 1.65, 0.0)).length() < 1e-4);
    }

    #[test]
    fn capture_schedule() {
        let moving = Capture {
            dir: PathBuf::from("x"),
            start: 10,
            count: 3,
            hold: 0,
        };
        assert_eq!(moving.step(9).capture, None);
        assert_eq!(moving.step(10).capture, Some(0));
        assert_eq!(moving.step(12).capture, Some(2));
        assert!(moving.step(12).done && !moving.step(11).done);
        assert_eq!(moving.step(12).path_frame, 12);
        // Reference: pose 10 for frames 0..4, captured at 3; pose 12 captured at 11.
        let reference = Capture { hold: 4, ..moving };
        assert_eq!(reference.step(0).path_frame, 10);
        assert_eq!(reference.step(2).capture, None);
        assert_eq!(reference.step(3).capture, Some(0));
        assert_eq!(reference.step(5).path_frame, 11);
        assert_eq!(reference.step(11).capture, Some(2));
        assert!(reference.step(11).done && !reference.step(7).done);
        assert_eq!(reference.file(2), PathBuf::from("x").join("frame_002.png"));
    }
}
