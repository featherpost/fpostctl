//! `fpostctl.toml`: the kit's settings and the state `update` and `rollback` need.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::address::OldAddress;
use crate::error::{CtlError, Result};
use crate::files;
use crate::i18n::Lang;
use crate::shown;
use crate::types::{Channel, DeployMode, Proxy};

/// The file name inside the deployment folder.
pub const FILE_NAME: &str = "fpostctl.toml";

/// The folder with the files from before a change of address, there from just before the first
/// file is written until the change is finished or undone.
pub const CHANGE_DIR: &str = ".change-host";

fn default_keep_snapshots() -> u32 {
    5
}

/// What `init` was told, kept so a stopped `init` can resume.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct InitAnswers {
    pub mode: DeployMode,
    pub public_host: String,
    pub admin_host: Option<String>,
    pub pages_host: Option<String>,
    pub proxy: Proxy,
    pub acme_email: Option<String>,
    pub data_path: String,
    /// More addresses for the app besides `127.0.0.1:3000` (`IP:PORT`), without Caddy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish: Vec<String>,
    /// The Docker network the deployment runs on; `None` for its own Compose network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// `network` is made by `init` (with `network_subnet` when given), not one already there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network_new: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_subnet: Option<String>,
    /// The reverse proxy's addresses for `TRUSTED_PROXIES`, with `publish`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_proxies: Vec<String>,
}

/// Written by the kit after each deploy.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct RunState {
    pub version: String,
    pub previous_version: Option<String>,
    pub last_update_snapshot: Option<String>,
    pub image: Option<String>,
    /// The version an update is moving to; set from just before the update writes the
    /// configuration until the new version runs.
    #[serde(default)]
    pub pending_version: Option<String>,
}

/// The whole file.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct CtlFile {
    pub proxy: Proxy,
    pub mode: DeployMode,
    pub channel: Channel,
    #[serde(default = "default_keep_snapshots")]
    pub keep_snapshots: u32,
    /// More addresses the app is published on besides `127.0.0.1:3000` (`IP:PORT`, the
    /// app's port 3000 inside), without Caddy. Written into `docker-compose.yml` by
    /// `init`, `update` and `config publish`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish: Vec<String>,
    /// The Docker network the containers join (external to the Compose project), written into
    /// `docker-compose.yml` by `init` and `update`; `None` for the project's own network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// The language of fpostctl's messages; `None` to follow the locale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<Lang>,
    pub init_step: Option<u8>,
    pub answers: Option<InitAnswers>,
    pub state: Option<RunState>,
    /// Names the blog had before, which the bundled Caddy redirects to today's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub old_addresses: Vec<OldAddress>,
}

impl CtlFile {
    /// Reads the file; `None` when the folder has none.
    pub fn load(dir: &Path) -> Result<Option<CtlFile>> {
        let path = dir.join(FILE_NAME);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(files::cannot_read(&path, &err)),
        };
        toml::from_str(&text).map(Some).map_err(|err| {
            CtlError::Failed(t!(
                en: "cannot read {}: {err}",
                vi: "không đọc được {}: {err}",
                path.display()
            ))
        })
    }

    /// Writes the file through a temporary one.
    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string(self).map_err(|err| {
            CtlError::Failed(t!(
                en: "cannot write {FILE_NAME}: {err}",
                vi: "không ghi được {FILE_NAME}: {err}"
            ))
        })?;
        files::replace(&dir.join(FILE_NAME), text.as_bytes(), None)
    }
}

/// [`CtlFile::load`], but a file that an unfinished change of address left damaged points to
/// `change-host`, which repairs it.
pub(crate) fn load(dir: &Path) -> Result<Option<CtlFile>> {
    CtlFile::load(dir).or_else(|err| {
        refuse_unfinished_change(dir)?;
        Err(err)
    })
}

/// The file of a finished deployment, or a usage error pointing to `init`; see [`load`].
pub fn require(dir: &Path) -> Result<CtlFile> {
    let file = load(dir)?.ok_or_else(|| {
        CtlError::Usage(t!(
            en: "no deployment in {}: run {init}, or name the folder of another one with \
                 --dir or {}",
            vi: "chưa có blog nào trong {}: hãy chạy {init}, hoặc chỉ ra thư mục của blog \
                 khác bằng --dir hoặc {}",
            dir.display(),
            crate::dir::DIR_ENV,
            init = shown::command("init")
        ))
    })?;
    if file.state.is_none() {
        return Err(init_not_finished());
    }
    Ok(file)
}

/// A usage error for a deployment whose `init` stopped half way.
pub(crate) fn init_not_finished() -> CtlError {
    CtlError::Usage(t!(
        en: "init has not finished: run {init}",
        vi: "init chưa chạy xong: hãy chạy {init}",
        init = shown::command("init")
    ))
}

/// What to say while a change of address is unfinished: its files are half old and half new,
/// and `change-host` puts back the old ones.
pub(crate) fn unfinished_change(dir: &Path) -> Option<String> {
    dir.join(CHANGE_DIR).exists().then(|| {
        t!(
            en: "a change of the blog's address did not finish: run `{change_host}` first, it puts the old addresses back",
            vi: "lần đổi tên miền trước chưa xong: hãy chạy `{change_host}` trước, lệnh này đưa lại các tên miền cũ",
            change_host = shown::command("change-host")
        )
    })
}

/// A usage error while a change of address is unfinished.
pub fn refuse_unfinished_change(dir: &Path) -> Result<()> {
    match unfinished_change(dir) {
        Some(why) => Err(CtlError::Usage(why)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CtlFile {
        CtlFile {
            proxy: Proxy::Caddy,
            mode: DeployMode::Split,
            channel: Channel::Stable,
            keep_snapshots: 5,
            publish: Vec::new(),
            network: None,
            lang: None,
            init_step: Some(3),
            answers: Some(InitAnswers {
                mode: DeployMode::Split,
                public_host: "blog.example.com".into(),
                admin_host: Some("admin.example.com".into()),
                pages_host: None,
                proxy: Proxy::Caddy,
                acme_email: Some("me@example.com".into()),
                data_path: "./data".into(),
                publish: Vec::new(),
                network: None,
                network_new: false,
                network_subnet: None,
                trusted_proxies: Vec::new(),
            }),
            state: Some(RunState {
                version: "0.4.1".into(),
                previous_version: Some("0.4.0".into()),
                last_update_snapshot: Some("20261214-184500-update".into()),
                image: None,
                pending_version: None,
            }),
            old_addresses: Vec::new(),
        }
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = sample();
        file.save(dir.path()).unwrap();
        assert_eq!(CtlFile::load(dir.path()).unwrap(), Some(file));
    }

    #[test]
    fn missing_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(CtlFile::load(dir.path()).unwrap(), None);
    }

    #[test]
    fn require_without_state_points_to_init() {
        let dir = tempfile::tempdir().unwrap();
        let err = require(dir.path()).unwrap_err();
        assert!(
            matches!(&err, CtlError::Usage(m) if m.starts_with("no deployment in ") && m.contains(": run fpostctl init, or name the folder"))
        );
        let mut file = sample();
        file.state = None;
        file.save(dir.path()).unwrap();
        let err = require(dir.path()).unwrap_err();
        assert!(
            matches!(&err, CtlError::Usage(m) if m == "init has not finished: run fpostctl init")
        );
        sample().save(dir.path()).unwrap();
        assert!(require(dir.path()).unwrap().state.is_some());
    }

    #[test]
    fn a_file_without_a_language_loads_as_none() {
        let text = "proxy = \"caddy\"\nmode = \"split\"\nchannel = \"stable\"\n";
        let file: CtlFile = toml::from_str(text).unwrap();
        assert_eq!(file.lang, None);
        assert!(!toml::to_string(&file).unwrap().contains("lang"));
    }

    #[test]
    fn the_language_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = sample();
        file.lang = Some(Lang::Vi);
        file.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(text.contains("\nlang = \"vi\"\n"), "{text}");
        assert_eq!(CtlFile::load(dir.path()).unwrap(), Some(file));
    }

    #[test]
    fn old_addresses_round_trip_and_are_left_out_when_empty() {
        use crate::address::OldRole;
        let dir = tempfile::tempdir().unwrap();
        let mut file = sample();
        assert!(!toml::to_string(&file).unwrap().contains("old_addresses"));
        file.old_addresses = vec![OldAddress {
            host: "old.example.com".into(),
            role: OldRole::Single,
        }];
        file.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(
            text.ends_with("[[old_addresses]]\nhost = \"old.example.com\"\nrole = \"single\"\n"),
            "{text}"
        );
        assert_eq!(CtlFile::load(dir.path()).unwrap(), Some(file));
    }

    #[test]
    fn save_is_atomic() {
        let dir = tempfile::tempdir().unwrap();
        sample().save(dir.path()).unwrap();
        sample().save(dir.path()).unwrap();
        assert!(dir.path().join("fpostctl.toml").exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn defaults_and_layout() {
        let text = "proxy = \"caddy\"\nmode = \"split\"\nchannel = \"stable\"\n\n[state]\nversion = \"0.4.1\"\n";
        let file: CtlFile = toml::from_str(text).unwrap();
        assert_eq!(file.keep_snapshots, 5);
        assert!(file.answers.is_none() && file.init_step.is_none());
        assert_eq!(file.state.unwrap().previous_version, None);
        let out = toml::to_string(&sample()).unwrap();
        assert!(out.starts_with("proxy = \"caddy\"\n"), "{out}");
        assert!(out.contains("\n[state]\n"), "{out}");
    }

    #[test]
    fn a_damaged_file_points_to_an_unfinished_change_of_address() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().is_none());
        std::fs::write(dir.path().join(FILE_NAME), "half").unwrap();
        let err = load(dir.path()).unwrap_err();
        assert!(matches!(&err, CtlError::Failed(m) if m.starts_with("cannot read ")));
        std::fs::create_dir(dir.path().join(CHANGE_DIR)).unwrap();
        let err = load(dir.path()).unwrap_err();
        assert!(matches!(&err, CtlError::Usage(m) if m.contains("`fpostctl change-host`")));
    }

    #[test]
    fn a_missing_deployment_is_explained_in_vietnamese() {
        crate::i18n::set(Lang::Vi);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            require(dir.path()).unwrap_err().to_string(),
            format!(
                "chưa có blog nào trong {}: hãy chạy fpostctl init, hoặc chỉ ra thư mục của blog \
                 khác bằng --dir hoặc FPOSTCTL_DIR",
                dir.path().display()
            )
        );
        let mut file = sample();
        file.state = None;
        file.save(dir.path()).unwrap();
        assert_eq!(
            require(dir.path()).unwrap_err().to_string(),
            "init chưa chạy xong: hãy chạy fpostctl init"
        );
    }
}
