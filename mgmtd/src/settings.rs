use crate::config::{RegisterClientMode, RegisterServerMode};
use crate::db::config::{self, Config};
use anyhow::{Result, anyhow, bail};
use clap::ValueEnum;
use rusqlite::Transaction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    RegisterClientMode,
    RegisterServerMode,
}

impl Setting {
    pub const ALL: &[Setting] = &[Setting::RegisterClientMode, Setting::RegisterServerMode];

    pub fn name(self) -> &'static str {
        match self {
            Setting::RegisterClientMode => "register-client-mode",
            Setting::RegisterServerMode => "register-server-mode",
        }
    }

    pub fn from_name(name: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|s| s.name() == name)
            .ok_or_else(|| {
                let names: Vec<_> = Self::ALL.iter().map(|s| s.name()).collect();
                anyhow!(
                    "Unknown config key {name:?}, valid keys: {}",
                    names.join(", ")
                )
            })
    }

    fn db_key(self) -> Config {
        match self {
            Setting::RegisterClientMode => Config::RegisterClientMode,
            Setting::RegisterServerMode => Config::RegisterServerMode,
        }
    }

    fn default_value(self) -> String {
        match self {
            Setting::RegisterClientMode => value_name(RegisterClientMode::Both),
            Setting::RegisterServerMode => value_name(RegisterServerMode::Approval),
        }
    }

    pub fn normalize(self, value: &str) -> Result<String> {
        let res = match self {
            Setting::RegisterClientMode => parse::<RegisterClientMode>(value).map(value_name),
            Setting::RegisterServerMode => parse::<RegisterServerMode>(value).map(value_name),
        };
        res.map_err(|err| anyhow!("{}: {err}", self.name()))
    }
}

fn parse<T: ValueEnum>(value: &str) -> Result<T> {
    T::from_str(value, true).map_err(|_| {
        let values: Vec<_> = T::value_variants()
            .iter()
            .filter_map(|v| v.to_possible_value())
            .map(|v| v.get_name().to_string())
            .collect();
        anyhow!(
            "Invalid value {value:?}, valid values: {}",
            values.join(", ")
        )
    })
}

fn value_name<T: ValueEnum>(value: T) -> String {
    value
        .to_possible_value()
        .map(|v| v.get_name().to_string())
        .unwrap_or_default()
}

pub fn validate<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<Vec<(Setting, String)>> {
    let mut res: Vec<(Setting, String)> = vec![];
    for (key, value) in entries {
        let setting = Setting::from_name(key)?;
        if res.iter().any(|(s, _)| *s == setting) {
            bail!("Config key {:?} given more than once", setting.name());
        }
        res.push((setting, setting.normalize(value)?));
    }
    Ok(res)
}

pub fn parse_assignments(assignments: &[String]) -> Result<Vec<(Setting, String)>> {
    let pairs = assignments
        .iter()
        .map(|a| {
            a.split_once('=')
                .filter(|(key, _)| !key.is_empty())
                .ok_or_else(|| anyhow!("Invalid assignment {a:?}, expected <key>=<value>"))
        })
        .collect::<Result<Vec<_>>>()?;
    validate(pairs)
}

pub fn get(tx: &Transaction, setting: Setting) -> Result<String> {
    Ok(config::get::<String>(tx, setting.db_key())?.unwrap_or_else(|| setting.default_value()))
}

pub fn set(tx: &Transaction, setting: Setting, value: &str) -> Result<()> {
    config::set(tx, setting.db_key(), setting.normalize(value)?)
}

pub fn register_client_mode(tx: &Transaction) -> Result<RegisterClientMode> {
    parse(&get(tx, Setting::RegisterClientMode)?)
}

pub fn register_server_mode(tx: &Transaction) -> Result<RegisterServerMode> {
    parse(&get(tx, Setting::RegisterServerMode)?)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::db::test::with_test_data;

    #[test]
    fn defaults_set_get() {
        with_test_data(|tx| {
            assert_eq!(register_client_mode(tx).unwrap(), RegisterClientMode::Both);
            assert_eq!(
                register_server_mode(tx).unwrap(),
                RegisterServerMode::Approval
            );

            set(tx, Setting::RegisterClientMode, "Token").unwrap();
            assert_eq!(get(tx, Setting::RegisterClientMode).unwrap(), "token");
            assert_eq!(register_client_mode(tx).unwrap(), RegisterClientMode::Token);

            set(tx, Setting::RegisterServerMode, "both").unwrap_err();
            assert_eq!(get(tx, Setting::RegisterServerMode).unwrap(), "approval");

            Setting::from_name("register-server-mode").unwrap();
            Setting::from_name("fs_uuid").unwrap_err();

            let parsed = parse_assignments(&[
                "register-client-mode=Auto".to_string(),
                "register-server-mode=disabled".to_string(),
            ])
            .unwrap();
            assert_eq!(parsed[0], (Setting::RegisterClientMode, "auto".to_string()));
            for bad in [
                "register-client-mode",
                "=auto",
                "register-client-mode=nope",
                "fs_uuid=1",
            ] {
                parse_assignments(&[bad.to_string()]).unwrap_err();
            }
            parse_assignments(&[
                "register-client-mode=auto".to_string(),
                "register-client-mode=both".to_string(),
            ])
            .unwrap_err();
        });
    }
}
