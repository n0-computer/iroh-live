//! `irl devices`: lists capture and playback devices.
//!
//! Every printed identifier is a valid `--video` or `--audio` value for
//! `irl publish`.

use std::fmt::Write as _;

use iroh_live::media::{audio, video};

/// Runs the `devices` command.
pub(crate) fn run(rt: &tokio::runtime::Runtime) -> n0_error::Result {
    let sections = rt.block_on(list());
    print!("{}", render(&sections));
    Ok(())
}

/// How many sizes to print per camera before summarising the rest.
///
/// A UVC camera often offers a dozen. Six show the range without a page of
/// output per device.
const MODES_SHOWN: usize = 6;

/// The widest identifier the name column makes room for.
///
/// Audio identifiers carry the whole ALSA card path and run past 90
/// characters. A longer identifier gets a line of its own, with its name
/// on the next line, in the name column.
const ID_COLUMN_MAX: usize = 40;

/// A device as `irl devices` lists it.
#[derive(Debug)]
struct Device {
    /// What `--video`, `--audio` or `--audio-output` takes.
    id: String,
    /// What the device calls itself, with any notes.
    name: String,
    /// Lines printed under the name, such as a camera's sizes.
    details: Vec<String>,
}

impl Device {
    /// Returns a device without details.
    fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            details: Vec::new(),
        }
    }
}

/// One kind of device, or the reason it could not be listed.
#[derive(Debug)]
struct Section {
    /// The kind, and the flag that takes it.
    title: &'static str,
    devices: Result<Vec<Device>, String>,
}

impl Section {
    /// Returns a section of `devices`, with a failed enumeration as its reason.
    fn new<T, E: std::fmt::Display>(
        title: &'static str,
        devices: Result<Vec<T>, E>,
        device: impl Fn(&T) -> Device,
    ) -> Self {
        Self {
            title,
            devices: devices
                .map(|devices| devices.iter().map(device).collect())
                .map_err(|err| err.to_string()),
        }
    }
}

/// Lays the sections out as plain text, the names in one column.
///
/// The column starts after the longest identifier up to [`ID_COLUMN_MAX`],
/// the same in every section, so the whole listing lines up.
fn render(sections: &[Section]) -> String {
    let width = sections
        .iter()
        .filter_map(|section| section.devices.as_ref().ok())
        .flatten()
        .map(|device| device.id.chars().count())
        .filter(|&len| len <= ID_COLUMN_MAX)
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for section in sections {
        let _ = writeln!(out, "{}", section.title);
        let mut lines = Vec::new();
        match &section.devices {
            Ok(devices) if devices.is_empty() => lines.push("(none found)".to_string()),
            Ok(devices) => {
                for device in devices {
                    if device.id.chars().count() > width {
                        lines.push(device.id.clone());
                        lines.push(format!("{:width$}  {}", "", device.name));
                    } else {
                        lines.push(format!("{:width$}  {}", device.id, device.name));
                    }
                    for detail in &device.details {
                        lines.push(format!("{:width$}    {detail}", ""));
                    }
                }
            }
            Err(err) => lines.push(format!("(unavailable: {err})")),
        }
        for line in lines {
            let _ = writeln!(out, "  {}", line.trim_end());
        }
        out.push('\n');
    }
    out
}

/// Returns the cameras, each with the sizes and frame rates it reports.
///
/// A rate the device lacks is silently replaced by the nearest one, so this
/// list is how a user picks `--renditions` values. Only Linux reports modes.
/// Other platforms report only the mode they picked, so their cameras list
/// the identifier alone.
async fn cameras() -> Section {
    let title = "Cameras (--video)";
    let cameras = match video::capture::cameras().await {
        Ok(cameras) => cameras,
        Err(err) => {
            return Section {
                title,
                devices: Err(err.to_string()),
            };
        }
    };

    let mut devices = Vec::new();
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    if !cameras.is_empty()
        && video::capture::camera_modes(Some(PIPEWIRE_DEFAULT_CAMERA))
            .await
            .is_ok()
    {
        // The modes are those of the device below it in the list.
        devices.push(Device::new(
            format!("cam:{PIPEWIRE_DEFAULT_CAMERA}"),
            "PipeWire's default camera, shared with other applications (what `cam` opens)",
        ));
    }
    for camera in &cameras {
        let mut device = Device::new(format!("cam:{}", camera.id), camera.name.clone());
        // A camera that reports no modes still has a usable identifier.
        if let Ok(modes) = video::capture::camera_modes(Some(&camera.id)).await {
            device.details = modes.iter().take(MODES_SHOWN).map(describe).collect();
            if modes.len() > MODES_SHOWN {
                let more = modes.len() - MODES_SHOWN;
                device.details.push(format!("... and {more} more"));
            }
        }
        devices.push(device);
    }
    Section {
        title,
        devices: Ok(devices),
    }
}

/// The camera id that opens PipeWire's default camera.
#[cfg(all(target_os = "linux", feature = "pipewire"))]
const PIPEWIRE_DEFAULT_CAMERA: &str = "pipewire";

/// Returns the screens.
///
/// On Linux with the `pipewire` feature, the desktop portal's picker comes
/// first, since it is what `screen` opens. The X11 displays follow. On a
/// Wayland session they are XWayland's, which shows only X11 windows, so a
/// capture of one is mostly black and they are marked as such.
async fn screens() -> Section {
    let mut devices = Vec::new();
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    devices.push(Device::new(
        format!("screen:{}", iroh_live::media::spec::PORTAL),
        "pick a screen in the desktop portal's dialog (what `screen` opens)",
    ));
    let xwayland = cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some();
    let note = if xwayland {
        ", XWayland: shows only X11 windows"
    } else {
        ""
    };
    let devices = match video::capture::displays().await {
        Ok(displays) => {
            devices.extend(displays.iter().map(|display| {
                Device::new(
                    format!("screen:{}", display.id),
                    format!(
                        "{} ({}x{}){note}",
                        display.name, display.width, display.height
                    ),
                )
            }));
            Ok(devices)
        }
        Err(err) if devices.is_empty() => Err(err.to_string()),
        Err(err) => {
            devices.push(Device::new("", format!("(no X11 displays: {err})")));
            Ok(devices)
        }
    };
    Section {
        title: "Screens (--video)",
        devices,
    }
}

/// Formats one size and its frame rates as a line under its camera.
///
/// The sizes are padded so their `x` lines up down the list.
fn describe(mode: &video::capture::Mode) -> String {
    let size = format!("{:>4}x{:<4}", mode.width, mode.height);
    if mode.framerates.is_empty() {
        // The driver described a continuous range instead of listing rates.
        return format!("{size}  (rates not listed)");
    }
    let rates: Vec<String> = mode.framerates.iter().map(rate).collect();
    format!("{size}  {} fps", rates.join(", "))
}

/// Formats a frame rate for reading.
///
/// Drivers report exact ratios, and NTSC rates are fractions (24000/1001 is
/// 23.976 fps). Whole rates print as "30", others with two decimals.
/// [`video::FrameRate`]'s own `Display` would print "30/1".
fn rate(rate: &video::FrameRate) -> String {
    let fps = rate.as_f64();
    if (fps - fps.round()).abs() < 0.005 {
        format!("{}", fps.round() as u64)
    } else {
        format!("{fps:.2}")
    }
}

/// Returns the name of an audio device, marked if it is the default.
///
/// ALSA names a card's subdevices "card, description" and leaves the
/// description empty for most, so the dangling separator is dropped.
fn audio_name(name: &str, default: bool) -> String {
    let name = name.trim_end_matches([',', ' ']);
    if default {
        format!("{name} (default)")
    } else {
        name.to_string()
    }
}

/// Returns every device section.
async fn list() -> Vec<Section> {
    let mut sections = vec![cameras().await];

    #[cfg(all(target_os = "linux", feature = "rpicam"))]
    sections.push(Section::new(
        "Raspberry Pi cameras (--video)",
        rpicam::cameras().await,
        |(id, name)| Device::new(*id, name.clone()),
    ));

    sections.push(screens().await);

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    sections.push(Section {
        title: "Windows (--video)",
        devices: Ok(vec![Device::new(
            format!("window:{}", iroh_live::media::spec::PORTAL),
            "pick a window in the desktop portal's dialog",
        )]),
    });

    // Window and app capture exist only on macOS (ScreenCaptureKit).
    #[cfg(target_os = "macos")]
    {
        sections.push(Section::new(
            "Windows (--video)",
            video::capture::windows().await,
            |window| {
                Device::new(
                    format!("window:{}", window.id),
                    format!(
                        "{} - {} ({}x{})",
                        window.app, window.title, window.width, window.height
                    ),
                )
            },
        ));
        sections.push(Section::new(
            "Applications (--video)",
            video::capture::apps().await,
            |app| Device::new(format!("app:{}", app.id), app.name.clone()),
        ));
    }

    sections.push(Section::new(
        "Audio inputs (--audio)",
        audio::capture::devices().await,
        |device| {
            Device::new(
                format!("mic:{}", device.id),
                audio_name(&device.name, device.default),
            )
        },
    ));

    // The id leads because it is what `irl watch --audio-output` takes.
    // Names alone do not tell a card's subdevices apart.
    sections.push(Section::new(
        "Audio outputs (--audio-output)",
        audio::playback::devices().await,
        |device| Device::new(device.id.clone(), audio_name(&device.name, device.default)),
    ));
    sections
}

#[cfg(all(target_os = "linux", feature = "rpicam"))]
pub(crate) mod rpicam {
    //! Raspberry Pi camera listing for `irl devices`.
    //!
    //! libcamera is reachable only through `rpicam-vid`, so this reports whether
    //! the binary is installed and which sensors it sees.

    use std::time::Duration;

    /// The binary that `iroh_live::media::VideoSource::rpicam` also runs.
    const RPICAM_VID: &str = "rpicam-vid";

    /// How long `--list-cameras` may run.
    ///
    /// Enumeration probes the I2C buses of the CSI connector and can hang on a
    /// half-seated ribbon cable. The other sections should still print.
    const LIST_TIMEOUT: Duration = Duration::from_secs(5);

    /// Returns the cameras `rpicam-vid --list-cameras` reports, as
    /// identifier and description.
    ///
    /// The error is a note for the section, returned when `rpicam-vid` is
    /// missing, fails to run, or times out.
    pub(super) async fn cameras() -> Result<Vec<(&'static str, String)>, String> {
        if !installed() {
            return Err(format!("{RPICAM_VID} is not on PATH"));
        }
        let listing = tokio::process::Command::new(RPICAM_VID)
            .arg("--list-cameras")
            .output();
        let listing = match tokio::time::timeout(LIST_TIMEOUT, listing).await {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => return Err(format!("{RPICAM_VID} would not run: {err}")),
            Err(_) => {
                return Err(format!(
                    "{RPICAM_VID} --list-cameras did not finish within {}s",
                    LIST_TIMEOUT.as_secs()
                ));
            }
        };
        Ok(String::from_utf8_lossy(&listing.stdout)
            .lines()
            .filter_map(camera_line)
            .collect())
    }

    /// Turns one `--list-cameras` line into an identifier and description.
    ///
    /// Camera lines look like `0 : imx219 [3280x2464 10-bit RGGB] (...)`. The
    /// index is dropped because `--video rpicam` takes no id.
    fn camera_line(line: &str) -> Option<(&'static str, String)> {
        let (index, description) = line.split_once(" : ")?;
        index.trim().parse::<u32>().ok()?;
        Some(("rpicam", description.trim().to_string()))
    }

    /// Returns whether `rpicam-vid` is on `PATH`.
    ///
    /// Checks for the binary only, because `--list-cameras` takes seconds.
    pub(crate) fn installed() -> bool {
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| dir.join(RPICAM_VID).is_file())
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn camera_lines_are_the_numbered_ones() {
            assert_eq!(
                camera_line("0 : imx219 [3280x2464 10-bit RGGB] (/base/soc/i2c0mux)"),
                Some((
                    "rpicam",
                    "imx219 [3280x2464 10-bit RGGB] (/base/soc/i2c0mux)".to_string()
                ))
            );
            assert_eq!(camera_line("Available cameras"), None);
            assert_eq!(camera_line("    Modes: 'SRGGB10_CSI2P' : 640x480"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Device, ID_COLUMN_MAX, Section, render};

    /// The names line up in one column across sections, and an identifier
    /// too long for it puts its name on the next line.
    #[test]
    fn names_share_a_column_and_long_ids_wrap() {
        let long = format!("mic:{}", "x".repeat(ID_COLUMN_MAX));
        let mut camera = Device::new("cam:0", "Webcam");
        camera.details.push(" 640x480   30 fps".to_string());
        let sections = [
            Section {
                title: "Cameras (--video)",
                devices: Ok(vec![camera]),
            },
            Section {
                title: "Audio inputs (--audio)",
                devices: Ok(vec![
                    Device::new("mic:default", "Default (default)"),
                    Device::new(long.clone(), "Long"),
                ]),
            },
            Section {
                title: "Screens (--video)",
                devices: Err("no display".to_string()),
            },
            Section {
                title: "Windows (--video)",
                devices: Ok(Vec::new()),
            },
        ];
        let expected = format!(
            "Cameras (--video)
  cam:0        Webcam
                  640x480   30 fps

Audio inputs (--audio)
  mic:default  Default (default)
  {long}
               Long

Screens (--video)
  (unavailable: no display)

Windows (--video)
  (none found)

"
        );
        assert_eq!(render(&sections), expected);
    }
}
