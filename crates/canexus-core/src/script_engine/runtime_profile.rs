//! Machine-local runtime selection and qualification policy.
//!
//! Resolution is inert: it neither starts a process nor grants service access.
//! The supervisor must apply and verify the resolved limits before activation.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Execution preference; all profiles use ordinary CPython.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeProfile {
    #[default]
    Standard,
    Performance,
    HighPerformance,
}

/// Identity collected by an explicitly authorized local interpreter probe.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeProbe {
    pub implementation: String,
    pub version: String,
    pub cache_tag: String,
    pub soabi: String,
    pub platform: String,
    pub machine: String,
    pub pointer_bits: u16,
    pub free_threaded: bool,
    pub jit_enabled: bool,
    pub packages: BTreeMap<String, String>,
}

/// Host-qualified capabilities, not claims made by the script or interpreter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QualifiedCapabilities {
    pub typed_can: bool,
    pub cpu_limit: bool,
    pub memory_limit: bool,
    pub affinity: bool,
    pub priority: bool,
    pub experimental_runtime: bool,
}

/// Explicit resource requirements in host-independent units.
/// A CPU budget of 100 percent represents one logical CPU.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceBudget {
    pub cpu_percent: Option<u16>,
    pub rss_bytes: Option<u64>,
    pub cpu_affinity: Vec<u16>,
    pub lower_priority: bool,
}

/// A local selection; never deserialize this from an ECU project manifest.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSelection {
    pub interpreter: PathBuf,
    pub profile: RuntimeProfile,
    pub expected_abi: String,
    pub expected_machine: String,
    pub expected_pointer_bits: u16,
    pub required_packages: BTreeMap<String, String>,
    pub require_typed_can: bool,
    pub allow_experimental: bool,
    pub resources: ResourceBudget,
}

/// Exact compatibility inputs for a locally compiled artifact.
///
/// This is a key contract, not an artifact loader or a cache authorization.
/// Store artifacts only in a trusted machine-local cache with a quota.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ArtifactCompatibility {
    pub source_sha256: String,
    pub runtime: RuntimeProbe,
    pub compiler_identity: String,
    pub target: String,
    pub cpu_features: BTreeSet<String>,
    pub flags: Vec<String>,
    pub signature: String,
    pub dependency_versions: BTreeMap<String, String>,
}

impl ArtifactCompatibility {
    /// Compute a versioned deterministic key; every compatibility field matters.
    pub fn key(&self) -> Result<String, serde_json::Error> {
        let bytes = serde_json::to_vec(self)?;
        let mut digest = Sha256::new();
        digest.update(b"canexus-native-artifact-v1\\0");
        digest.update(bytes);
        Ok(format!("{:x}", digest.finalize()))
    }
}

/// Explicitly resolved transport preference; no implicit SDK behavior change.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataPreference {
    Json,
    TypedCan,
}

/// Host-side resolution report. This does not constitute a launch approval.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EffectiveRuntime {
    pub profile: RuntimeProfile,
    pub interpreter: PathBuf,
    pub identity: RuntimeProbe,
    pub data: DataPreference,
    pub batch_items: u16,
    pub max_bytes: u32,
    pub resources: ResourceBudget,
    pub diagnostics: Vec<&'static str>,
}

/// Incompatible required capabilities fail closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeResolutionError {
    InvalidInterpreter,
    IncompatibleIdentity,
    IncompatiblePackage,
    ExperimentalRuntime,
    MissingTypedCan,
    InvalidBudget,
    MissingCpuLimit,
    MissingMemoryLimit,
    MissingAffinity,
    MissingPriority,
}

impl RuntimeSelection {
    /// Resolve against observed identity and independently qualified host features.
    ///
    /// The caller must bind the probe and qualification to this exact executable
    /// and environment revision. Do not cache across environment changes.
    pub fn resolve(
        &self,
        probe: &RuntimeProbe,
        qualified: QualifiedCapabilities,
    ) -> Result<EffectiveRuntime, RuntimeResolutionError> {
        use RuntimeResolutionError as Error;

        if !self.interpreter.is_absolute() || !self.interpreter.is_file() {
            return Err(Error::InvalidInterpreter);
        }
        if probe.implementation != "cpython"
            || probe.version.is_empty()
            || probe.cache_tag.is_empty()
            || probe.soabi.is_empty()
            || probe.soabi != self.expected_abi
            || probe.machine != self.expected_machine
            || !matches!(probe.platform.as_str(), "linux" | "win32")
            || !matches!(probe.pointer_bits, 32 | 64)
            || probe.pointer_bits != self.expected_pointer_bits
        {
            return Err(Error::IncompatibleIdentity);
        }
        if (probe.free_threaded || probe.jit_enabled)
            && !(self.allow_experimental && qualified.experimental_runtime)
        {
            return Err(Error::ExperimentalRuntime);
        }
        if self
            .required_packages
            .iter()
            .any(|(name, version)| probe.packages.get(name) != Some(version))
        {
            return Err(Error::IncompatiblePackage);
        }
        if self.require_typed_can && !qualified.typed_can {
            return Err(Error::MissingTypedCan);
        }

        let budget = &self.resources;
        if budget.cpu_percent == Some(0)
            || budget.rss_bytes == Some(0)
            || (self.profile == RuntimeProfile::HighPerformance
                && (budget.cpu_percent.is_none() || budget.rss_bytes.is_none()))
        {
            return Err(Error::InvalidBudget);
        }
        if budget.cpu_percent.is_some() && !qualified.cpu_limit {
            return Err(Error::MissingCpuLimit);
        }
        if budget.rss_bytes.is_some() && !qualified.memory_limit {
            return Err(Error::MissingMemoryLimit);
        }
        if !budget.cpu_affinity.is_empty() && !qualified.affinity {
            return Err(Error::MissingAffinity);
        }
        if budget.lower_priority && !qualified.priority {
            return Err(Error::MissingPriority);
        }

        let prefer_typed = self.require_typed_can || self.profile != RuntimeProfile::Standard;
        let mut diagnostics = Vec::new();
        let data = if prefer_typed && qualified.typed_can {
            DataPreference::TypedCan
        } else {
            if prefer_typed {
                diagnostics.push("typed CAN not qualified; portable baseline selected");
            }
            DataPreference::Json
        };

        // Preserve the bounded baseline until comparative measurements justify
        // changing presets. Flush timing remains owned by the capture session.
        Ok(EffectiveRuntime {
            profile: self.profile,
            interpreter: self.interpreter.clone(),
            identity: probe.clone(),
            data,
            batch_items: 32,
            max_bytes: 65_536,
            resources: budget.clone(),
            diagnostics,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (RuntimeSelection, RuntimeProbe) {
        let probe = RuntimeProbe {
            implementation: "cpython".into(),
            version: "3.13.5".into(),
            cache_tag: "cpython-313".into(),
            soabi: "cpython-313-test".into(),
            platform: if cfg!(windows) { "win32" } else { "linux" }.into(),
            machine: "test-machine".into(),
            pointer_bits: 64,
            free_threaded: false,
            jit_enabled: false,
            packages: BTreeMap::new(),
        };
        let selection = RuntimeSelection {
            interpreter: std::env::current_exe().unwrap(),
            profile: RuntimeProfile::Standard,
            expected_abi: probe.soabi.clone(),
            expected_machine: probe.machine.clone(),
            expected_pointer_bits: probe.pointer_bits,
            required_packages: BTreeMap::new(),
            require_typed_can: false,
            allow_experimental: false,
            resources: ResourceBudget::default(),
        };
        (selection, probe)
    }

    #[test]
    fn standard_and_performance_preserve_baseline_without_evidence() {
        let (mut selection, probe) = fixture();
        let capabilities = QualifiedCapabilities::default();
        let standard = selection.resolve(&probe, capabilities).unwrap();
        assert_eq!(standard.data, DataPreference::Json);
        selection.profile = RuntimeProfile::Performance;
        let fallback = selection.resolve(&probe, capabilities).unwrap();
        assert_eq!(fallback.data, standard.data);
        assert_eq!(fallback.batch_items, standard.batch_items);
        assert!(!fallback.diagnostics.is_empty());
        selection.require_typed_can = true;
        assert_eq!(
            selection.resolve(&probe, capabilities),
            Err(RuntimeResolutionError::MissingTypedCan)
        );
    }

    #[test]
    fn rejects_incompatible_abi_package_and_experimental_runtime() {
        let (mut selection, mut probe) = fixture();
        probe.soabi.push('t');
        assert_eq!(
            selection.resolve(&probe, QualifiedCapabilities::default()),
            Err(RuntimeResolutionError::IncompatibleIdentity)
        );
        probe.soabi = selection.expected_abi.clone();
        selection
            .required_packages
            .insert("numpy".into(), "2.2.6".into());
        assert_eq!(
            selection.resolve(&probe, QualifiedCapabilities::default()),
            Err(RuntimeResolutionError::IncompatiblePackage)
        );
        selection.required_packages.clear();
        probe.free_threaded = true;
        selection.allow_experimental = true;
        assert_eq!(
            selection.resolve(&probe, QualifiedCapabilities::default()),
            Err(RuntimeResolutionError::ExperimentalRuntime)
        );
    }

    #[test]
    fn artifact_key_changes_with_signature_and_abi() {
        let (_, probe) = fixture();
        let mut artifact = ArtifactCompatibility {
            source_sha256: "source".into(),
            runtime: probe,
            compiler_identity: "compiler".into(),
            target: "target".into(),
            cpu_features: BTreeSet::new(),
            flags: Vec::new(),
            signature: "i64 -> i64".into(),
            dependency_versions: BTreeMap::new(),
        };
        let original = artifact.key().unwrap();
        assert_eq!(original, artifact.key().unwrap());
        artifact.signature = "f64 -> f64".into();
        assert_ne!(original, artifact.key().unwrap());
        let signature_key = artifact.key().unwrap();
        artifact.runtime.soabi.push('t');
        assert_ne!(signature_key, artifact.key().unwrap());
    }

    #[test]
    fn high_performance_requires_enforceable_budgets() {
        let (mut selection, probe) = fixture();
        selection.profile = RuntimeProfile::HighPerformance;
        assert_eq!(
            selection.resolve(&probe, QualifiedCapabilities::default()),
            Err(RuntimeResolutionError::InvalidBudget)
        );
        selection.resources.cpu_percent = Some(100);
        selection.resources.rss_bytes = Some(256 * 1024 * 1024);
        assert_eq!(
            selection.resolve(&probe, QualifiedCapabilities::default()),
            Err(RuntimeResolutionError::MissingCpuLimit)
        );
        let capabilities = QualifiedCapabilities {
            typed_can: true,
            cpu_limit: true,
            memory_limit: true,
            ..QualifiedCapabilities::default()
        };
        let resolved = selection.resolve(&probe, capabilities).unwrap();
        assert_eq!(resolved.data, DataPreference::TypedCan);
        assert_eq!(resolved.resources, selection.resources);
    }
}
