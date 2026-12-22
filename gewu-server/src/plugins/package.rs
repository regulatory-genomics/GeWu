//! Package validation is shared by activation and the local installer.
use super::runtime::RuntimeEnvironment;
use anyhow::{Context, Result, anyhow, ensure};
use gewu_protocol::plugin::{Backend, Manifest, Object, SCHEMA, ViewKind};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};
use tokio::process::Command;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginEntry {
    /// An empty package path means "use the active marketplace generation".
    #[serde(default)]
    pub package: PathBuf,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub settings: Object,
    #[serde(default)]
    pub workspace_settings: BTreeMap<String, Object>,
    #[serde(default)]
    pub service_origins: Vec<String>,
    #[serde(default)]
    pub sources: BTreeMap<String, PathBuf>,
}

impl std::fmt::Debug for PluginEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginEntry")
            .field("package", &self.package)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct Package {
    pub root: PathBuf,
    pub manifest: Manifest,
    executable: PathBuf,
    pub(crate) skills: Vec<gewu_tools::SkillInfo>,
    settings_validator: Option<jsonschema::Validator>,
}

pub fn validator(schema: &Value) -> Result<jsonschema::Validator> {
    // No network/filesystem retriever: embedded $defs and local document refs only.
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(schema)
        .map_err(|_| anyhow!("invalid or unresolved JSON Schema"))
}

pub fn validate(validator: &jsonschema::Validator, value: &Value) -> Result<()> {
    validator.validate(value).map_err(|err| {
        // Report the constraint, not the rejected value (settings may contain credentials).
        let hint = match err.kind() {
            jsonschema::error::ValidationErrorKind::Pattern { pattern } => {
                format!("expected pattern {pattern}")
            }
            jsonschema::error::ValidationErrorKind::Required { property } => {
                format!("missing required field {property}")
            }
            _ => format!("expected constraint {}", err.schema_path()),
        };
        anyhow!(
            "schema validation failed at {}: {hint}",
            err.instance_path()
        )
    })
}

pub fn wire_validator(definition: &str) -> Result<jsonschema::Validator> {
    let mut schema: Value = serde_json::from_str(SCHEMA)?;
    schema["$ref"] = format!("#/$defs/{definition}").into();
    validator(&schema)
}

pub fn contained(root: &Path, path: &Path) -> Result<PathBuf> {
    let candidate = root.join(path);
    let path = candidate.canonicalize().with_context(|| {
        format!(
            "path does not exist: {} (workspace root: {})",
            candidate.display(),
            root.display()
        )
    })?;
    ensure!(
        path.starts_with(root),
        "path escapes its root: {} is outside {}",
        path.display(),
        root.display()
    );
    Ok(path)
}

pub fn relative(path: &str) -> Result<&Path> {
    let path = Path::new(path);
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "expected a contained relative path"
    );
    Ok(path)
}

impl Package {
    pub fn read(path: &Path) -> Result<Self> {
        let root = path
            .canonicalize()
            .context("could not locate plugin package")?;
        let manifest_path = contained(&root, Path::new("plugin.json"))?;
        ensure!(
            manifest_path.is_file() && manifest_path.metadata()?.len() <= 1024 * 1024,
            "invalid plugin.json file"
        );
        let wire: Value = serde_json::from_slice(&fs::read(manifest_path)?)?;
        validate(&wire_validator("Manifest")?, &wire)?;
        let manifest: Manifest = serde_json::from_value(wire)?;
        ensure!(
            manifest.provides.len() <= 64
                && manifest
                    .provides
                    .iter()
                    .all(|(cap, tool)| gewu_protocol::expert::capability_id(cap)
                        && !tool.trim().is_empty()),
            "invalid plugin capabilities"
        );
        let Backend::Stdio { entry, .. } = &manifest.backend;
        let executable = contained(&root, relative(entry)?)?;
        ensure!(executable.is_file(), "plugin entry is not a file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                executable.metadata()?.permissions().mode() & 0o111 != 0,
                "plugin entry is not executable"
            );
        }
        let mut ids = HashSet::new();
        for view in &manifest.views {
            ensure!(ids.insert(view.id.clone()), "duplicate view id");
            if let ViewKind::Webview {
                entry,
                state_schema,
            } = &view.kind
            {
                ensure!(
                    contained(&root, relative(entry)?)?.is_file(),
                    "plugin view is not a file"
                );
                validator(&Value::Object(state_schema.clone()))?;
            }
            if let ViewKind::Webapp { state_schema, .. } = &view.kind {
                validator(&Value::Object(state_schema.clone()))?;
            }
        }
        let settings_validator = manifest
            .settings_schema
            .as_ref()
            .map(|schema| validator(&Value::Object(schema.clone())))
            .transpose()?;
        let skills = if let Ok(dir) = contained(&root, Path::new("skills")) {
            gewu_tools::skill::discover(&[dir])
                .into_iter()
                .map(|mut skill| {
                    skill.name = format!("{}:{}", manifest.id, skill.name);
                    skill
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            root,
            manifest,
            executable,
            skills,
            settings_validator,
        })
    }

    pub fn validate_settings(&self, settings: &Object) -> Result<()> {
        let Some(validator) = &self.settings_validator else {
            return Ok(());
        };
        let value = Value::Object(settings.clone());
        if let Err(error) = validator.validate(&value) {
            let path = error.instance_path().to_string();
            let path = if path.is_empty() { "/" } else { &path };
            // The generic validator message can include the user's settings values.
            if let jsonschema::error::ValidationErrorKind::Required { property } = error.kind() {
                anyhow::bail!("invalid settings at {path}: missing required property {property}");
            }
            anyhow::bail!(
                "invalid settings at {path}: check the plugin's settings schema ({})",
                error.schema_path()
            );
        }
        Ok(())
    }

    pub fn command(&self, cwd: &Path) -> Command {
        let Backend::Stdio { args, .. } = &self.manifest.backend;
        let mut command = Command::new(&self.executable);
        command.args(args).current_dir(cwd).env_clear();
        for key in ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "SYSTEMROOT"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
    }

    /// Add the host-owned runtime ABI to a normal adapter command. The
    /// Source packages keep their own development command.
    pub fn command_with_runtime(&self, cwd: &Path, runtime: &RuntimeEnvironment) -> Command {
        let mut command = self.command(cwd);
        for (key, value) in runtime.variables() {
            command.env(key, value);
        }
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Mutex, OnceLock};

    #[test]
    fn plugin_command_isolates_footprint_inputs() {
        static ENV: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = ENV.get_or_init(|| Mutex::new(())).lock().unwrap();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("plugin.json"),
            r#"{"apiVersion":"gewu.plugin/v1","id":"demo","title":"Demo","version":"1.0.0","scope":"workspace","backend":{"connector":"gewu-stdio","config":{"entry":"adapter"}}}"#,
        )
        .unwrap();
        let adapter = temp.path().join("adapter");
        std::fs::write(&adapter, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
        let package = Package::read(temp.path()).unwrap();

        let previous_reference = std::env::var_os("TACHYON_FOOTPRINT_REFERENCE");
        let previous_bias = std::env::var_os("TACHYON_FOOTPRINT_BIAS");
        unsafe {
            std::env::set_var("TACHYON_FOOTPRINT_REFERENCE", "/tmp/hg38.fa");
            std::env::set_var("TACHYON_FOOTPRINT_BIAS", "/tmp/bias.json");
        }
        let command = package.command(temp.path());
        let envs: BTreeMap<_, _> = command
            .as_std()
            .get_envs()
            .filter_map(|(key, value)| Some((key.to_str()?, value?.to_str()?)))
            .collect();
        unsafe {
            match previous_reference {
                Some(value) => std::env::set_var("TACHYON_FOOTPRINT_REFERENCE", value),
                None => std::env::remove_var("TACHYON_FOOTPRINT_REFERENCE"),
            }
            match previous_bias {
                Some(value) => std::env::set_var("TACHYON_FOOTPRINT_BIAS", value),
                None => std::env::remove_var("TACHYON_FOOTPRINT_BIAS"),
            }
        }

        assert!(!envs.contains_key("TACHYON_FOOTPRINT_REFERENCE"));
        assert!(!envs.contains_key("TACHYON_FOOTPRINT_BIAS"));
    }
}

pub fn copy_dir(source: &Path, dest: &Path) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let to = dest.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&to)?;
            copy_dir(&entry.path(), &to)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), to)?;
        } else {
            anyhow::bail!("package may not contain symlinks or special files");
        }
    }
    Ok(())
}
