//! A unit's own settings: values that belong to one board and not to its kind.
//!
//! The board file describes every board of a kind and comes with the image. Some values differ
//! from one unit to the next, such as a sensor's calibration: they are measured on the unit and
//! kept on its data partition, in a file the board file's `[host] unit_settings` names:
//!
//! ```toml
//! format = "lemnos.unit-settings"
//! schema_version = 1
//!
//! [devices.orientation]
//! mag_bias_x_ut = 59.42
//! mag_soft_iron_xx = 0.9556
//! ```
//!
//! Each `[devices.ID]` table's keys are put over that device's `config` when the daemon starts:
//! a key the board file also sets takes the unit's value. The drivers check the result as they
//! check any config. The file holds values only; it cannot add, remove or rewire a device.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::BoardFile;

/// The `format` a unit settings file declares.
pub const UNIT_FORMAT: &str = "lemnos.unit-settings";
/// The newest `schema_version` this build reads.
pub const UNIT_SCHEMA_VERSION: u32 = 1;

/// Why a unit settings file was not used. The file is used whole or not at all.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum UnitSettingsError {
    #[error("{0}")]
    Parse(String),
    #[error("format is {0:?}, expected {UNIT_FORMAT:?}")]
    Format(String),
    #[error("schema_version {0} is newer than {UNIT_SCHEMA_VERSION}")]
    Version(u32),
    #[error("[devices.{0}] {1}: values are numbers, booleans or strings")]
    Value(String, String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitFile {
    format: String,
    schema_version: u32,
    #[serde(default)]
    devices: BTreeMap<String, toml::Table>,
}

impl BoardFile {
    /// Puts a unit's settings (`text`, the file `[host] unit_settings` names) over its devices'
    /// `config`. Returns a line for each device it changed, and one for each table that names no
    /// device of this board, which is ignored. On an error nothing is changed.
    ///
    /// # Errors
    ///
    /// The file is not TOML, declares another format or a newer schema, has a key outside
    /// `format`, `schema_version` and `[devices]`, or a value that is not a number, boolean or
    /// string.
    pub fn apply_unit_settings(&mut self, text: &str) -> Result<Vec<String>, UnitSettingsError> {
        let file: UnitFile =
            toml::from_str(text).map_err(|e| UnitSettingsError::Parse(e.to_string()))?;
        if file.format != UNIT_FORMAT {
            return Err(UnitSettingsError::Format(file.format));
        }
        if file.schema_version > UNIT_SCHEMA_VERSION {
            return Err(UnitSettingsError::Version(file.schema_version));
        }
        for (id, table) in &file.devices {
            for (key, value) in table {
                if !matches!(
                    value,
                    toml::Value::Integer(_)
                        | toml::Value::Float(_)
                        | toml::Value::Boolean(_)
                        | toml::Value::String(_)
                ) {
                    return Err(UnitSettingsError::Value(id.clone(), key.clone()));
                }
            }
        }
        let mut notes = Vec::new();
        for (id, table) in file.devices {
            let Some(device) = self.devices.iter_mut().find(|d| d.id == id) else {
                notes.push(format!("unit settings for {id:?}: no such device, ignored"));
                continue;
            };
            let keys: Vec<&str> = table.keys().map(String::as_str).collect();
            notes.push(format!("unit settings for {id:?}: {}", keys.join(", ")));
            for (key, value) in table {
                device.config.insert(key, value);
            }
        }
        Ok(notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::parse;

    fn board() -> BoardFile {
        parse(
            "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"b\"\n\
             [[devices]]\nid = \"orientation\"\ndriver = \"orientation\"\n\
             config = { mode = \"6axis\", kp = 1.0 }\n\
             [[devices]]\nid = \"mag\"\ndriver = \"bmm150\"\nbus = \"i2c-1\"\n",
        )
        .expect("the board parses")
    }

    const HEAD: &str = "format = \"lemnos.unit-settings\"\nschema_version = 1\n";

    #[test]
    fn a_units_values_go_over_its_devices_config() {
        let mut b = board();
        let notes = b
            .apply_unit_settings(&format!(
                "{HEAD}[devices.orientation]\nmode = \"9axis\"\nmag_bias_x_ut = 59.42\n\
                 [devices.gone]\nx = 1\n"
            ))
            .expect("the settings apply");
        let config = &b.devices[0].config;
        assert_eq!(config["mode"].as_str(), Some("9axis"));
        assert_eq!(config["mag_bias_x_ut"].as_float(), Some(59.42));
        assert_eq!(config["kp"].as_float(), Some(1.0));
        assert!(b.devices[1].config.is_empty());
        assert_eq!(
            notes,
            [
                "unit settings for \"gone\": no such device, ignored",
                "unit settings for \"orientation\": mag_bias_x_ut, mode",
            ]
        );
    }

    #[test]
    fn a_bad_file_changes_nothing_and_says_why() {
        let cases = [
            (
                "format = \"lemnos.board\"\nschema_version = 1\n",
                "format is \"lemnos.board\"",
            ),
            (
                "format = \"lemnos.unit-settings\"\nschema_version = 2\n",
                "schema_version 2 is newer than 1",
            ),
            ("not toml [", "TOML"),
        ];
        for (text, said) in cases {
            let mut b = board();
            let err = b.apply_unit_settings(text).unwrap_err().to_string();
            assert!(err.contains(said) || said == "TOML", "{err}");
            assert_eq!(b, board());
        }
        let mut b = board();
        let err = b
            .apply_unit_settings(&format!(
                "{HEAD}[devices.mag]\ndata_rate = 30\n[devices.orientation]\nbias = [1, 2]\n"
            ))
            .unwrap_err();
        assert_eq!(
            err,
            UnitSettingsError::Value("orientation".into(), "bias".into())
        );
        // The good table before the bad one was not applied either.
        assert_eq!(b, board());
        let err = b
            .apply_unit_settings(&format!("{HEAD}devices_extra = 1\n"))
            .unwrap_err();
        assert!(matches!(err, UnitSettingsError::Parse(_)), "{err}");
    }

    #[test]
    fn the_host_key_must_be_an_absolute_path() {
        let text = |path: &str| {
            format!(
                "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"b\"\n\
                 [host]\nunit_settings = \"{path}\"\n"
            )
        };
        assert_eq!(
            parse(&text("/data/lemnos/unit.toml"))
                .unwrap()
                .host
                .unit_settings
                .as_deref(),
            Some("/data/lemnos/unit.toml")
        );
        let err = parse(&text("unit.toml")).unwrap_err().to_string();
        assert!(
            err.contains("unit_settings") && err.contains("absolute"),
            "{err}"
        );
    }
}
