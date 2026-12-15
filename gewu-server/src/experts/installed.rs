//! Host-wide immutable content only; never share workspace bindings or grants.
use super::*;
use anyhow::ensure;
use gewu_protocol::expert::{ExpertBindings, PreparedExpert, digest_valid};

impl ExpertCatalog {
    pub(super) fn installed_experts(&self) -> Result<Vec<PreparedExpert>> {
        let directory = self.root.join("installed/sha256");
        if !directory.exists() {
            return Ok(vec![]);
        }
        let mut experts = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(digest) = name.to_str().filter(|s| digest_valid(s)) else {
                continue;
            };
            let bytes =
                gewu_tools::workflow::evaluation::read_bounded(&entry.path(), 16 * 1024 * 1024)?;
            ensure!(
                crate::plugins::artifacts::sha256_bytes(&bytes) == digest,
                "DIGEST_MISMATCH: installed Expert cache changed"
            );
            let cached: CachedExpert = serde_json::from_slice(&bytes)?;
            cached.validate()?;
            ensure!(
                cached.expert.bindings == ExpertBindings::default()
                    && cached.expert.datasets.is_empty(),
                "INVALID_CONTENT: installed cache contains workspace bindings or data"
            );
            experts.push(cached.expert);
        }
        Ok(experts)
    }

    pub(super) fn installed(&self, reference: &str) -> Result<Option<PreparedExpert>> {
        let references = self
            .config
            .aliases
            .get(reference)
            .cloned()
            .unwrap_or_else(|| vec![reference.to_owned()]);
        let mut candidates = self
            .installed_experts()?
            .into_iter()
            .filter(|expert| references.contains(&expert.pin.reference))
            .collect::<Vec<_>>();
        ensure!(
            candidates.len() <= 1,
            "VERSION_CONFLICT: installed exact reference is ambiguous"
        );
        Ok(candidates.pop())
    }
}
