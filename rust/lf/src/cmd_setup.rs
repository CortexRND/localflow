//! `setup install-app`: LocalFlow.app is distributed as a prebuilt native
//! macOS bundle (`lf-desktop`) installed by `install.sh`.

use std::path::Path;

use anyhow::Result;
use lf_core::home::expand_user;

use crate::args::SetupCommand;
use crate::{fail, native, Io};

pub(crate) const INSTALL_APP_HINT: &str =
    "LocalFlow.app is installed as a prebuilt native macOS bundle; run install.sh to install it.";

pub(crate) fn run(command: SetupCommand, _io: &mut Io<'_>) -> Result<()> {
    match command {
        SetupCommand::InstallApp => {
            let dest = expand_user(&Path::new("~").join("Applications"))?;
            if native::is_native_app(&dest.join("LocalFlow.app")) {
                return fail(native::NATIVE_APP);
            }
            fail(INSTALL_APP_HINT)
        }
    }
}
