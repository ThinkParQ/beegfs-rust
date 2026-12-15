use super::*;
use crate::settings;

pub(crate) async fn set_config(
    app: &impl App,
    req: pm::SetConfigRequest,
) -> Result<pm::SetConfigResponse> {
    fail_on_pre_shutdown(app)?;

    if req.entries.is_empty() {
        return Err(anyhow!("No config entries given")).status_code(Code::InvalidArgument);
    }

    let entries = settings::validate(req.entries.iter().map(|e| (e.key(), e.value())))
        .status_code(Code::InvalidArgument)?;

    app.write_tx({
        let entries = entries.clone();
        move |tx| {
            for (setting, value) in &entries {
                settings::set(tx, *setting, value)?;
            }
            Ok(())
        }
    })
    .await?;

    for (setting, value) in &entries {
        log::info!("Set config {} = {value}", setting.name());
    }

    Ok(pm::SetConfigResponse {
        entries: entries
            .into_iter()
            .map(|(setting, value)| pm::ConfigEntry {
                key: Some(setting.name().to_string()),
                value: Some(value),
            })
            .collect(),
    })
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::app::test::*;
    use crate::grpc::get_config::get_config;

    fn entry(key: &str, value: &str) -> pm::ConfigEntry {
        pm::ConfigEntry {
            key: Some(key.to_string()),
            value: Some(value.to_string()),
        }
    }

    async fn get(app: &TestApp) -> Vec<(String, String)> {
        get_config(app, pm::GetConfigRequest { keys: vec![] })
            .await
            .unwrap()
            .entries
            .into_iter()
            .map(|e| (e.key().to_string(), e.value().to_string()))
            .collect()
    }

    #[tokio::test]
    async fn set_and_get() {
        let app = TestApp::new().await;

        assert_eq!(
            get(&app).await,
            [
                ("register-client-mode".to_string(), "auto".to_string()),
                ("register-server-mode".to_string(), "auto".to_string()),
            ]
        );

        let set = set_config(
            &app,
            pm::SetConfigRequest {
                entries: vec![
                    entry("register-client-mode", "Token"),
                    entry("register-server-mode", "disabled"),
                ],
            },
        )
        .await
        .unwrap();
        assert_eq!(set.entries[0].value(), "token");
        assert_eq!(get(&app).await[0].1, "token");
        assert_eq!(get(&app).await[1].1, "disabled");

        for entries in [
            vec![],
            vec![entry("fs_uuid", "1")],
            vec![entry("register-server-mode", "token")],
            vec![
                entry("register-client-mode", "auto"),
                entry("register-client-mode", "both"),
            ],
            vec![
                entry("register-client-mode", "auto"),
                entry("register-server-mode", "nope"),
            ],
        ] {
            set_config(&app, pm::SetConfigRequest { entries })
                .await
                .unwrap_err();
        }
        assert_eq!(get(&app).await[0].1, "token");

        get_config(
            &app,
            pm::GetConfigRequest {
                keys: vec!["identities_version".to_string()],
            },
        )
        .await
        .unwrap_err();
    }
}
