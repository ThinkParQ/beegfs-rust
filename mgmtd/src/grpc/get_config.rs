use super::*;
use crate::settings::{self, Setting};

pub(crate) async fn get_config(
    app: &impl App,
    req: pm::GetConfigRequest,
) -> Result<pm::GetConfigResponse> {
    let keys = if req.keys.is_empty() {
        Setting::ALL.to_vec()
    } else {
        req.keys
            .iter()
            .map(|key| Setting::from_name(key))
            .collect::<Result<Vec<_>>>()
            .status_code(Code::InvalidArgument)?
    };

    let entries = app
        .read_tx(move |tx| {
            keys.into_iter()
                .map(|setting| {
                    Ok(pm::ConfigEntry {
                        key: Some(setting.name().to_string()),
                        value: Some(settings::get(tx, setting)?),
                    })
                })
                .collect::<Result<Vec<_>>>()
        })
        .await?;

    Ok(pm::GetConfigResponse { entries })
}
