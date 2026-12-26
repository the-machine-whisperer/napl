use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Environment {
    pub home: Option<OsString>,
    pub xdg_config: Option<OsString>,
    pub xdg_data: Option<OsString>,
    pub path: Option<OsString>,
}

pub fn read() -> Environment {
    Environment {
        home: std::env::var_os("HOME"),
        xdg_config: std::env::var_os("XDG_CONFIG_HOME"),
        xdg_data: std::env::var_os("XDG_DATA_HOME"),
        path: std::env::var_os("PATH"),
    }
}

impl Environment {
    pub fn home_dir(&self) -> Option<PathBuf> {
        self.home
            .clone()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    pub fn git_config_dir(&self) -> Option<PathBuf> {
        self.xdg_config
            .clone()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| self.home_dir().map(|home| home.join(".config")))
    }
}
