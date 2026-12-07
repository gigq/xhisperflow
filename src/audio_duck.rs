//! Lowers whatever is playing while a recording is in progress and puts it
//! back afterwards (`audio-duck-percent`): the system output volume where the
//! output has one, otherwise the volume inside the apps doing the playing.

#[cfg(target_os = "macos")]
mod apps;

/// How far the volume may drift from the ducked level and still count as ours
/// to restore. Anything larger means the user changed it mid-recording.
const RESTORE_TOLERANCE: f32 = 0.01;

trait VolumeBackend {
    /// Output volume as a 0.0-1.0 scalar, or `None` when it cannot be read.
    fn volume(&self) -> Option<f32>;
    fn set_volume(&self, volume: f32) -> bool;
}

/// Holds playback volume down until it is dropped.
pub struct AudioDuck {
    _held: Held,
}

enum Held {
    Output(#[allow(dead_code)] OutputDuck),
    #[cfg(target_os = "macos")]
    Apps(#[allow(dead_code)] apps::AppDuck),
}

impl AudioDuck {
    /// Lowers playback by `percent` of its current level. Returns `None` when
    /// ducking is off or there is nothing that can be lowered.
    pub fn engage(percent: f32) -> Option<Self> {
        if !ducking_enabled(percent) {
            return None;
        }
        let held = match platform::default_output() {
            Some(output) => Held::Output(OutputDuck::engage_with(output, percent)?),
            None => Self::engage_apps(percent)?,
        };
        Some(Self { _held: held })
    }

    /// The fallback for outputs with no volume control, such as USB DACs.
    #[cfg(target_os = "macos")]
    fn engage_apps(percent: f32) -> Option<Held> {
        apps::AppDuck::engage(percent).map(Held::Apps)
    }

    #[cfg(not(target_os = "macos"))]
    fn engage_apps(_percent: f32) -> Option<Held> {
        None
    }

    /// Blocks until volume changed inside apps has been put back; for use
    /// before the process exits.
    #[cfg(target_os = "macos")]
    pub fn wait_for_restores() {
        apps::wait_for_restores();
    }
}

/// Holds the system output volume down until it is dropped.
struct OutputDuck {
    backend: Box<dyn VolumeBackend>,
    original: f32,
    ducked: f32,
}

impl OutputDuck {
    fn engage_with(backend: Box<dyn VolumeBackend>, percent: f32) -> Option<Self> {
        if !ducking_enabled(percent) {
            return None;
        }
        let original = backend.volume()?;
        let target = ducked_volume(original, percent);
        if original - target <= f32::EPSILON || !backend.set_volume(target) {
            return None;
        }
        // Devices quantize volume, so compare against what actually took.
        let ducked = backend.volume().unwrap_or(target);
        if ducked >= original {
            return None;
        }
        Some(Self {
            backend,
            original,
            ducked,
        })
    }
}

impl Drop for OutputDuck {
    fn drop(&mut self) {
        // Leave the volume alone if it was changed while we held it down.
        if self
            .backend
            .volume()
            .is_some_and(|current| (current - self.ducked).abs() <= RESTORE_TOLERANCE)
        {
            self.backend.set_volume(self.original);
        }
    }
}

fn ducking_enabled(percent: f32) -> bool {
    percent.is_finite() && percent > 0.0
}

fn ducked_volume(original: f32, percent: f32) -> f32 {
    (original * (1.0 - percent.clamp(0.0, 100.0) / 100.0)).clamp(0.0, 1.0)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::VolumeBackend;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectHasProperty(object: u32, address: *const AudioObjectPropertyAddress) -> u8;
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
            data: *mut c_void,
        ) -> i32;
        fn AudioObjectSetPropertyData(
            object: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: u32,
            data: *const c_void,
        ) -> i32;
    }

    const fn fourcc(code: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*code)
    }

    const SYSTEM_OBJECT: u32 = 1;
    const UNKNOWN_OBJECT: u32 = 0;
    const DEFAULT_OUTPUT_DEVICE: AudioObjectPropertyAddress = AudioObjectPropertyAddress {
        selector: fourcc(b"dOut"),
        scope: fourcc(b"glob"),
        element: 0,
    };
    // The same volume the menu bar slider and volume keys drive.
    const VIRTUAL_MAIN_VOLUME: AudioObjectPropertyAddress = AudioObjectPropertyAddress {
        selector: fourcc(b"vmvc"),
        scope: fourcc(b"outp"),
        element: 0,
    };

    /// Pinned to the device that was ducked, so a default-output change
    /// mid-recording still restores the right one.
    struct OutputDevice(u32);

    pub(super) fn default_output() -> Option<Box<dyn VolumeBackend>> {
        let mut device = UNKNOWN_OBJECT;
        let mut size = size_of::<u32>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &DEFAULT_OUTPUT_DEVICE,
                0,
                ptr::null(),
                &mut size,
                (&raw mut device).cast(),
            )
        };
        if status != 0 || device == UNKNOWN_OBJECT {
            return None;
        }
        if unsafe { AudioObjectHasProperty(device, &VIRTUAL_MAIN_VOLUME) } == 0 {
            return None;
        }
        Some(Box::new(OutputDevice(device)))
    }

    impl VolumeBackend for OutputDevice {
        fn volume(&self) -> Option<f32> {
            let mut volume = 0.0f32;
            let mut size = size_of::<f32>() as u32;
            let status = unsafe {
                AudioObjectGetPropertyData(
                    self.0,
                    &VIRTUAL_MAIN_VOLUME,
                    0,
                    ptr::null(),
                    &mut size,
                    (&raw mut volume).cast(),
                )
            };
            (status == 0 && volume.is_finite()).then_some(volume.clamp(0.0, 1.0))
        }

        fn set_volume(&self, volume: f32) -> bool {
            let volume = volume.clamp(0.0, 1.0);
            let status = unsafe {
                AudioObjectSetPropertyData(
                    self.0,
                    &VIRTUAL_MAIN_VOLUME,
                    0,
                    ptr::null(),
                    size_of::<f32>() as u32,
                    (&raw const volume).cast(),
                )
            };
            status == 0
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::{VolumeBackend, parse_wpctl_node_id, parse_wpctl_volume};
    use std::process::{Command, Stdio};

    const DEFAULT_SINK: &str = "@DEFAULT_AUDIO_SINK@";

    /// A PipeWire sink addressed through `wpctl`, pinned to the node that was
    /// ducked when its id could be resolved.
    struct Sink(String);

    pub(super) fn default_output() -> Option<Box<dyn VolumeBackend>> {
        let target = wpctl(&["inspect", DEFAULT_SINK])
            .and_then(|output| parse_wpctl_node_id(&output))
            .map(|id| id.to_string())
            .unwrap_or_else(|| DEFAULT_SINK.to_string());
        let sink = Sink(target);
        sink.volume()?;
        Some(Box::new(sink))
    }

    impl VolumeBackend for Sink {
        fn volume(&self) -> Option<f32> {
            parse_wpctl_volume(&wpctl(&["get-volume", &self.0])?)
        }

        fn set_volume(&self, volume: f32) -> bool {
            wpctl(&["set-volume", &self.0, &format!("{:.4}", volume.max(0.0))]).is_some()
        }
    }

    fn wpctl(args: &[&str]) -> Option<String> {
        let output = Command::new("wpctl")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// Parses `wpctl get-volume` output such as `Volume: 0.45 [MUTED]`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_wpctl_volume(output: &str) -> Option<f32> {
    let volume = output
        .trim()
        .strip_prefix("Volume:")?
        .split_whitespace()
        .next()?
        .parse::<f32>()
        .ok()?;
    (volume.is_finite() && volume >= 0.0).then_some(volume)
}

/// Parses the node id from the first line of `wpctl inspect`, such as
/// `id 52, type PipeWire:Interface:Node`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_wpctl_node_id(output: &str) -> Option<u32> {
    output
        .lines()
        .next()?
        .trim()
        .strip_prefix("id ")?
        .split(',')
        .next()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::{OutputDuck, VolumeBackend, parse_wpctl_node_id, parse_wpctl_volume};
    use std::cell::Cell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct FakeOutput {
        volume: Rc<Cell<Option<f32>>>,
        settable: bool,
    }

    impl FakeOutput {
        fn at(volume: f32) -> Self {
            Self {
                volume: Rc::new(Cell::new(Some(volume))),
                settable: true,
            }
        }

        fn level(&self) -> f32 {
            self.volume.get().unwrap()
        }
    }

    impl VolumeBackend for FakeOutput {
        fn volume(&self) -> Option<f32> {
            self.volume.get()
        }

        fn set_volume(&self, volume: f32) -> bool {
            if self.settable {
                self.volume.set(Some(volume));
            }
            self.settable
        }
    }

    fn engage(output: &FakeOutput, percent: f32) -> Option<OutputDuck> {
        OutputDuck::engage_with(Box::new(output.clone()), percent)
    }

    #[test]
    fn ducks_by_percent_of_current_volume_and_restores_on_drop() {
        let output = FakeOutput::at(0.5);
        let duck = engage(&output, 80.0).expect("ducked");
        assert!((output.level() - 0.1).abs() < 1e-6);
        drop(duck);
        assert_eq!(output.level(), 0.5);

        let output = FakeOutput::at(0.6);
        let duck = engage(&output, 100.0).expect("ducked");
        assert_eq!(output.level(), 0.0);
        drop(duck);
        assert_eq!(output.level(), 0.6);
    }

    #[test]
    fn disabled_or_pointless_ducking_leaves_volume_untouched() {
        for percent in [0.0, -10.0, f32::NAN, f32::INFINITY] {
            let output = FakeOutput::at(0.5);
            assert!(engage(&output, percent).is_none());
            assert_eq!(output.level(), 0.5);
        }
        let silent = FakeOutput::at(0.0);
        assert!(engage(&silent, 80.0).is_none());
        assert_eq!(silent.level(), 0.0);
    }

    #[test]
    fn output_without_volume_control_is_skipped() {
        let unreadable = FakeOutput {
            volume: Rc::new(Cell::new(None)),
            settable: true,
        };
        assert!(engage(&unreadable, 80.0).is_none());

        let fixed = FakeOutput {
            settable: false,
            ..FakeOutput::at(0.5)
        };
        assert!(engage(&fixed, 80.0).is_none());
        assert_eq!(fixed.level(), 0.5);
    }

    #[test]
    fn manual_volume_change_while_ducked_is_kept() {
        let output = FakeOutput::at(0.5);
        let duck = engage(&output, 80.0).expect("ducked");
        output.volume.set(Some(0.3));
        drop(duck);
        assert_eq!(output.level(), 0.3);

        let output = FakeOutput::at(0.5);
        let duck = engage(&output, 80.0).expect("ducked");
        output.volume.set(None);
        drop(duck);
        assert_eq!(output.volume.get(), None);
    }

    #[test]
    fn parses_wpctl_output() {
        assert_eq!(parse_wpctl_volume("Volume: 0.45\n"), Some(0.45));
        assert_eq!(parse_wpctl_volume("Volume: 1.20 [MUTED]\n"), Some(1.2));
        assert_eq!(parse_wpctl_volume("Volume: -1.0"), None);
        assert_eq!(parse_wpctl_volume("Volume: nan"), None);
        assert_eq!(parse_wpctl_volume(""), None);
        assert_eq!(
            parse_wpctl_node_id("id 52, type PipeWire:Interface:Node\n    node.name = \"x\"\n"),
            Some(52)
        );
        assert_eq!(parse_wpctl_node_id("Translate ID error"), None);
    }
}
