use super::XState;
use log::warn;
use std::collections::HashMap;
use xcb::x;

impl XState {
    pub(crate) fn set_xsettings_owner(&self) {
        self.connection
            .send_and_check_request(&x::SetSelectionOwner {
                owner: self.settings.window,
                selection: self.atoms.xsettings,
                time: x::CURRENT_TIME,
            })
            .unwrap();
        let reply = self
            .connection
            .wait_for_reply(self.connection.send_request(&x::GetSelectionOwner {
                selection: self.atoms.xsettings,
            }))
            .unwrap();

        if reply.owner() != self.settings.window {
            warn!(
                "Could not get XSETTINGS selection (owned by {:?})",
                reply.owner()
            );
        }
    }

    pub(crate) fn update_global_scale(&mut self, scale: f64) {
        self.settings.set_scale(scale);
        self.publish_xsettings();
        self.update_xft_dpi_resource(self.settings.xft_dpi());
    }

    /// Mirrors the X cursor theme and size into XSETTINGS, which GTK on X11 prefers over its
    /// settings.ini.
    pub(super) fn update_cursor_settings(&mut self) {
        let Some(resources) = self.resource_manager() else {
            return;
        };
        let source = cursor_source(
            &resources,
            std::env::var("XCURSOR_THEME").ok().as_deref(),
            std::env::var("XCURSOR_SIZE").ok().as_deref(),
        );
        // libXcursor's theme when none is configured.
        self.cursor_themes
            .load(source.theme.as_deref().unwrap_or("default"));
        if self.settings.set_cursor_source(source) {
            self.publish_xsettings();
        }
    }

    fn publish_xsettings(&self) {
        self.connection
            .send_and_check_request(&x::ChangeProperty {
                window: self.settings.window,
                mode: x::PropMode::Replace,
                property: self.atoms.xsettings_settings,
                r#type: self.atoms.xsettings_settings,
                data: &self.settings.as_data(),
            })
            .unwrap();
    }
}

/// The DPI consider 1x scale by X11.
const DEFAULT_DPI: i32 = 96;
/// I don't know why, but the DPI related xsettings seem to
/// divide the DPI by 1024.
const DPI_SCALE_FACTOR: i32 = 1024;

const XFT_DPI: &str = "Xft/DPI";
const GDK_WINDOW_SCALE: &str = "Gdk/WindowScalingFactor";
const GDK_UNSCALED_DPI: &str = "Gdk/UnscaledDPI";
const GTK_CURSOR_THEME_NAME: &str = "Gtk/CursorThemeName";
const GTK_CURSOR_THEME_SIZE: &str = "Gtk/CursorThemeSize";

/// Cursor theme and unscaled cursor size, as configured for X clients.
#[derive(Debug, Default, PartialEq, Eq)]
struct CursorSource {
    theme: Option<String>,
    size: Option<u32>,
}

/// The X resource database wins over the environment, separately for each value.
fn cursor_source(
    resources: &[u8],
    env_theme: Option<&str>,
    env_size: Option<&str>,
) -> CursorSource {
    let resource = |name: &[u8]| {
        resources
            .split(|byte| *byte == b'\n')
            .rev()
            .find_map(|line| {
                let separator = line.iter().position(|byte| *byte == b':')?;
                (line[..separator].trim_ascii() == name)
                    .then(|| std::str::from_utf8(line[separator + 1..].trim_ascii()).ok())?
            })
    };
    let theme = |value: Option<&str>| value.filter(|v| !v.is_empty()).map(str::to_owned);
    let size = |value: Option<&str>| value?.parse().ok().filter(|size| *size > 0);

    CursorSource {
        theme: theme(resource(b"Xcursor.theme")).or_else(|| theme(env_theme)),
        size: size(resource(b"Xcursor.size")).or_else(|| size(env_size)),
    }
}

/// X clients load cursor images in physical pixels, so the configured size has to be scaled.
fn cursor_theme_size(size: u32, scale: f64) -> i32 {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (f64::from(size) * scale).round().clamp(8.0, 256.0) as i32
}

pub(super) struct Settings {
    window: x::Window,
    serial: u32,
    settings: HashMap<&'static str, IntSetting>,
    scale: f64,
    cursor: CursorSource,
    cursor_theme: Option<StringSetting>,
}

struct StringSetting {
    value: String,
    last_change_serial: u32,
}

#[derive(Copy, Clone)]
struct IntSetting {
    value: i32,
    last_change_serial: u32,
}

mod setting_type {
    pub const INTEGER: u8 = 0;
    pub const STRING: u8 = 1;
}

impl Settings {
    pub(super) fn new(connection: &xcb::Connection, atoms: &super::Atoms, root: x::Window) -> Self {
        let window = connection.generate_id();
        connection
            .send_and_check_request(&x::CreateWindow {
                wid: window,
                width: 1,
                height: 1,
                depth: 0,
                parent: root,
                x: 0,
                y: 0,
                border_width: 0,
                class: x::WindowClass::InputOnly,
                visual: x::COPY_FROM_PARENT,
                value_list: &[],
            })
            .expect("Couldn't create window for settings");

        let s = Settings {
            window,
            serial: 0,
            settings: HashMap::from([
                (
                    XFT_DPI,
                    IntSetting {
                        value: DEFAULT_DPI * DPI_SCALE_FACTOR,
                        last_change_serial: 0,
                    },
                ),
                (
                    GDK_WINDOW_SCALE,
                    IntSetting {
                        value: 1,
                        last_change_serial: 0,
                    },
                ),
                (
                    GDK_UNSCALED_DPI,
                    IntSetting {
                        value: DEFAULT_DPI * DPI_SCALE_FACTOR,
                        last_change_serial: 0,
                    },
                ),
            ]),
            scale: 1.0,
            cursor: CursorSource::default(),
            cursor_theme: None,
        };

        connection
            .send_and_check_request(&x::ChangeProperty {
                window,
                mode: x::PropMode::Replace,
                property: atoms.xsettings_settings,
                r#type: atoms.xsettings_settings,
                data: &s.as_data(),
            })
            .unwrap();

        s
    }

    fn as_data(&self) -> Vec<u8> {
        // https://specifications.freedesktop.org/xsettings-spec/0.5/#format

        let mut data = vec![
            // GTK seems to use this value for byte order from the X.h header,
            // so I assume I can use it too.
            x::ImageOrder::LsbFirst as u8,
            // unused
            0,
            0,
            0,
        ];

        data.extend_from_slice(&self.serial.to_le_bytes());
        let count = self.settings.len() + usize::from(self.cursor_theme.is_some());
        data.extend_from_slice(&(count as u32).to_le_bytes());

        fn insert_with_padding(data: &[u8], out: &mut Vec<u8>) {
            out.extend_from_slice(data);
            // See https://x.org/releases/X11R7.7/doc/xproto/x11protocol.html#Syntactic_Conventions_b
            let num_padding_bytes = (4 - (data.len() % 4)) % 4;
            out.extend(std::iter::repeat_n(0, num_padding_bytes));
        }

        for (name, setting) in &self.settings {
            data.extend_from_slice(&[setting_type::INTEGER, 0]);
            data.extend_from_slice(&(name.len() as u16).to_le_bytes());
            insert_with_padding(name.as_bytes(), &mut data);
            data.extend_from_slice(&setting.last_change_serial.to_le_bytes());
            data.extend_from_slice(&setting.value.to_le_bytes());
        }

        if let Some(theme) = &self.cursor_theme {
            let name = GTK_CURSOR_THEME_NAME;
            data.extend_from_slice(&[setting_type::STRING, 0]);
            data.extend_from_slice(&(name.len() as u16).to_le_bytes());
            insert_with_padding(name.as_bytes(), &mut data);
            data.extend_from_slice(&theme.last_change_serial.to_le_bytes());
            data.extend_from_slice(&(theme.value.len() as u32).to_le_bytes());
            insert_with_padding(theme.value.as_bytes(), &mut data);
        }

        data
    }

    /// Returns whether the source differs from the last one, i.e. XSETTINGS must be republished.
    fn set_cursor_source(&mut self, source: CursorSource) -> bool {
        if self.cursor == source {
            return false;
        }
        self.cursor = source;
        self.serial += 1;
        self.apply_cursor();
        true
    }

    /// Recomputes the cursor settings, marking only the values that changed with the current serial.
    fn apply_cursor(&mut self) {
        let last_change_serial = self.serial;

        let theme = self.cursor.theme.as_ref();
        if self.cursor_theme.as_ref().map(|t| &t.value) != theme {
            self.cursor_theme = theme.map(|value| StringSetting {
                value: value.clone(),
                last_change_serial,
            });
        }

        match self.cursor.size {
            Some(size) => {
                let value = cursor_theme_size(size, self.scale);
                if self.settings.get(GTK_CURSOR_THEME_SIZE).map(|s| s.value) != Some(value) {
                    let setting = IntSetting {
                        value,
                        last_change_serial,
                    };
                    self.settings.insert(GTK_CURSOR_THEME_SIZE, setting);
                }
            }
            None => {
                self.settings.remove(GTK_CURSOR_THEME_SIZE);
            }
        }
    }

    fn set_scale(&mut self, scale: f64) {
        self.serial += 1;

        let scale = scale.max(1.0);
        let setting = IntSetting {
            value: (scale * DEFAULT_DPI as f64 * DPI_SCALE_FACTOR as f64).round() as i32,
            last_change_serial: self.serial,
        };
        self.settings.entry(XFT_DPI).insert_entry(setting);
        // Gdk/WindowScalingFactor + Gdk/UnscaledDPI is identical to setting
        // GDK_SCALE = scale and then GDK_DPI_SCALE = 1 / scale.
        self.settings
            .entry(GDK_UNSCALED_DPI)
            .insert_entry(IntSetting {
                value: setting.value / scale as i32,
                last_change_serial: self.serial,
            });
        self.settings
            .entry(GDK_WINDOW_SCALE)
            .insert_entry(IntSetting {
                value: scale as i32,
                last_change_serial: self.serial,
            });
        self.scale = scale;
        self.apply_cursor();
    }

    fn xft_dpi(&self) -> i32 {
        let setting = self.settings.get(XFT_DPI).unwrap();
        (setting.value as f64 / DPI_SCALE_FACTOR as f64).round() as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(theme: Option<&str>, size: Option<u32>) -> CursorSource {
        CursorSource {
            theme: theme.map(str::to_owned),
            size,
        }
    }

    #[test]
    fn cursor_size_follows_scale() {
        assert_eq!(cursor_theme_size(32, 1.0), 32);
        assert_eq!(cursor_theme_size(32, 1.25), 40);
        assert_eq!(cursor_theme_size(24, 1.5), 36);
        assert_eq!(cursor_theme_size(33, 1.25), 41);
        assert_eq!(cursor_theme_size(32, 0.0), 32);
        assert_eq!(cursor_theme_size(32, -1.0), 32);
        assert_eq!(cursor_theme_size(32, f64::NAN), 32);
        assert_eq!(cursor_theme_size(32, f64::INFINITY), 32);
        assert_eq!(cursor_theme_size(2, 1.0), 8);
        assert_eq!(cursor_theme_size(200, 2.0), 256);
    }

    #[test]
    fn cursor_source_prefers_resources_over_environment() {
        let resources = b"Xft.dpi:\t120\nXcursor.theme:\tBreeze_Light\nXcursor.size: 32\n";
        assert_eq!(
            cursor_source(resources, Some("Adwaita"), Some("24")),
            source(Some("Breeze_Light"), Some(32))
        );
        assert_eq!(
            cursor_source(b"Xcursor.size:\t48", Some("Adwaita"), Some("24")),
            source(Some("Adwaita"), Some(48))
        );
        assert_eq!(
            cursor_source(b"Xcursor.size:\tbig\n", None, Some("24")),
            source(None, Some(24))
        );
        assert_eq!(
            cursor_source(b"Xft.dpi:\t96\n", Some(""), Some("0")),
            source(None, None)
        );
        assert_eq!(cursor_source(b"", None, None), source(None, None));
    }
}
