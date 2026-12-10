use std::path::PathBuf;

use anyhow::Context;

use crate::{
    apt::AptOverrides,
    config::Config,
    driver::{DriverType, Persistence, config::DriverOverrides},
};

/// Inputs for resolving a [`TestIntent`].
#[derive(Debug, Clone)]
pub struct TestIntentInput {
    pub source_dir: PathBuf,
    pub config_file: Option<PathBuf>,
    pub driver: Option<DriverType>,
    pub env: Option<String>,
    pub persistent: Option<Persistence>,
    /// `--notify`, overriding the configured notifications.
    pub notify: Option<bool>,
    pub strict: bool,
    pub changes: Option<PathBuf>,
    pub allow_host_test: bool,
    pub distro: Option<String>,
    pub apt_overrides: AptOverrides,
    pub driver_overrides: DriverOverrides,
}

/// Fully resolved description of *how* a TestRun executes.
///
/// Does not include *which* artifacts are being tested.
#[derive(Debug, Clone)]
pub struct TestIntent {
    pub source_dir: PathBuf,
    pub driver: Option<DriverType>,
    pub env: Option<String>,
    pub strict: bool,
    pub changes: Option<PathBuf>,
    pub allow_host_test: bool,
    pub distro: Option<String>,
    pub config: Config,
    pub apt_overrides: AptOverrides,
    pub driver_overrides: DriverOverrides,
}

pub fn resolve_test_intent(input: TestIntentInput) -> anyhow::Result<TestIntent> {
    // Canonicalized: Environment ids and registry lookups key on the
    // source_dir string, so all entry points must agree on one spelling.
    let source_dir =
        std::fs::canonicalize(input.source_dir).context("resolving source dir failed")?;

    let mut config = Config::load(Some(&source_dir), input.config_file.as_deref())?;

    if let Some(persistent) = input.persistent {
        if input.env.is_some() && persistent == Persistence::No {
            anyhow::bail!(
                "--env targets an existing Environment and cannot be combined with --persistent=no"
            );
        }
        config.driver.persistent = persistent;
    }
    config.override_notify(input.notify);
    let apt_overrides = input.apt_overrides.clone();
    input.apt_overrides.apply(&mut config.apt);

    let changes = if let Some(changes) = input.changes {
        Some(std::path::absolute(changes).context("resolving --changes path failed")?)
    } else {
        None
    };

    Ok(TestIntent {
        source_dir,
        driver: input.driver,
        env: input.env,
        strict: input.strict,
        changes,
        allow_host_test: input.allow_host_test,
        distro: input.distro,
        config,
        apt_overrides,
        driver_overrides: input.driver_overrides,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::config::DriverOverrides;

    fn asset_config() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("assets")
            .join("config1.toml")
    }

    fn base_input(source_dir: PathBuf) -> TestIntentInput {
        TestIntentInput {
            source_dir,
            config_file: Some(asset_config()),
            driver: None,
            env: None,
            persistent: None,
            notify: None,
            strict: false,
            changes: None,
            allow_host_test: false,
            distro: None,
            apt_overrides: AptOverrides::default(),
            driver_overrides: DriverOverrides::default(),
        }
    }

    #[test]
    fn resolve_applies_persistent_override() -> anyhow::Result<()> {
        let dir = std::env::temp_dir();
        let mut input = base_input(dir);
        input.persistent = Some(Persistence::No);

        let intent = resolve_test_intent(input)?;
        assert_eq!(intent.config.driver.persistent, Persistence::No);
        Ok(())
    }

    #[test]
    fn resolve_absolutizes_source_dir() -> anyhow::Result<()> {
        let dir = std::env::temp_dir();
        let intent = resolve_test_intent(base_input(dir.clone()))?;
        assert!(intent.source_dir.is_absolute());
        assert_eq!(intent.source_dir, std::fs::canonicalize(&dir)?);
        Ok(())
    }
}
