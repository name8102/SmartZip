//! Compile one resolved configuration snapshot before creating task dependencies.
use crate::{
    layout::{OutputLayoutPolicy, SingleRootNamePolicy},
    ExtractWorkflowRequest,
};
use smartzip_config as config;
use smartzip_core::EmbeddedScanMode as Mode;
use smartzip_sdk::{HitAction, ScanScope};

/// Desktop configuration and command presets are shorthand. Never use
/// an action to decide whether a direct open may bypass the scanner.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EmbeddedPolicy {
    pub scope: ScanScope,
    pub action: Mode,
}
impl From<Mode> for EmbeddedPolicy {
    fn from(mode: Mode) -> Self {
        Self {
            scope: match mode {
                Mode::Ignore => ScanScope::Off,
                Mode::Auto => ScanScope::Auto,
                _ => ScanScope::Deep,
            },
            action: match mode {
                Mode::Largest | Mode::Ask => mode,
                _ => Mode::All,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledRunPolicy {
    resolved: config::ResolvedConfig,
    explicit_roots: bool,
    hit_actions: [Option<HitAction>; 2],
    pub(crate) scan_read_limit: Option<u64>,
    pub(crate) charge_roots: bool,
    pub(crate) require_name_decision: bool,
}
impl CompiledRunPolicy {
    pub fn compile(resolved: config::ResolvedConfig) -> std::io::Result<Self> {
        resolved.values.validate()?;
        Ok(Self {
            resolved,
            explicit_roots: false,
            hit_actions: [None, None],
            scan_read_limit: None,
            charge_roots: false,
            require_name_decision: false,
        })
    }

    /// Untrusted selections may not discover sibling files. Discovery inside
    /// the task's own output tree is unaffected.
    pub fn without_root_discovery(mut self) -> Self {
        self.explicit_roots = true;
        self
    }

    /// A host-driven nested layer is a fresh service process. Charge its
    /// roots without changing their source identity or cleanup authority.
    pub fn charge_root_candidates(mut self) -> Self {
        self.charge_roots = true;
        self
    }

    pub fn require_name_decision(mut self) -> Self {
        self.require_name_decision = true;
        self
    }

    pub(crate) fn discover_roots(&self) -> bool {
        !self.explicit_roots && self.values().extraction.volumes.auto_discover
    }
    pub fn resolved(&self) -> &config::ResolvedConfig {
        &self.resolved
    }
    pub fn values(&self) -> &config::SmartZipConfig {
        &self.resolved.values
    }
    pub fn reads_state(&self) -> bool {
        self.values().state.mode != config::StateMode::Off
    }
    pub fn writes_state(&self) -> bool {
        self.values().state.mode == config::StateMode::ReadWrite
    }
    pub fn needs_database(&self) -> bool {
        let c = self.values();
        self.reads_state()
            && (c.state.known_files != config::StateMode::Off
                || self.writes_state()
                    && (c.state.history
                        || c.passwords.mode != config::PasswordMode::Off
                            && !c.passwords.sources.is_empty()
                            && (c.passwords.save_success || c.passwords.record_statistics))
                || c.passwords.mode == config::PasswordMode::Auto
                    && c.passwords.sources.iter().any(|s| {
                        matches!(
                            s,
                            config::PasswordSource::Known | config::PasswordSource::Database
                        )
                    }))
    }
    pub fn apply_request(&self, request: &mut ExtractWorkflowRequest) {
        let c = self.values();
        request.recursion_limit = if c.extraction.recursion.enabled {
            c.extraction.recursion.max_depth
        } else {
            Some(0)
        };
        request.layout_policy = match c.extraction.output.layout {
            config::Layout::Conservative => OutputLayoutPolicy::Conservative,
            config::Layout::Smart => OutputLayoutPolicy::Smart,
            config::Layout::Raw => OutputLayoutPolicy::Raw,
            config::Layout::FlatSingle => OutputLayoutPolicy::FlatSingle,
        };
        request.single_root_name_policy = match c.extraction.output.single_root_name {
            config::SingleRootName::Auto => SingleRootNamePolicy::Auto,
            config::SingleRootName::Archive => SingleRootNamePolicy::PreferArchiveName,
            config::SingleRootName::Inner => SingleRootNamePolicy::PreferInnerName,
            config::SingleRootName::PreserveBoth => SingleRootNamePolicy::PreserveBoth,
        };
        if !matches!(
            request.encoding_mode,
            smartzip_core::EncodingMode::PerMember(_)
        ) {
            request.encoding_mode = if ["auto", "backend"]
                .contains(&c.extraction.encoding.mode.to_ascii_lowercase().as_str())
            {
                smartzip_core::EncodingMode::Auto
            } else {
                smartzip_core::EncodingMode::Override(c.extraction.encoding.mode.clone())
            };
        }
        request.limits = c.limits.clone();
        if let Some(directory) = &c.extraction.output.directory {
            if c.extraction.output.destination == config::Destination::Directory {
                request.output_dir = directory.clone();
            }
        }
    }

    pub fn resolve_request(
        &self,
        mut request: ExtractWorkflowRequest,
    ) -> std::io::Result<ExtractWorkflowRequest> {
        self.apply_request(&mut request);
        request.output_dir = std::path::absolute(&request.output_dir)?;
        request.inputs = request
            .inputs
            .into_iter()
            .map(std::path::absolute)
            .collect::<std::io::Result<Vec<_>>>()?;
        Ok(request)
    }
    pub fn with_scan_read_limit(mut self, limit: Option<u64>) -> Self {
        self.scan_read_limit = limit;
        self
    }
    pub fn with_hit_actions(mut self, root: Option<HitAction>, nested: Option<HitAction>) -> Self {
        self.hit_actions = [root, nested];
        self
    }
    pub(crate) fn embedded(&self, root: bool) -> EmbeddedPolicy {
        let c = &self.values().extraction.embedded;
        let mode = if root {
            match c.root {
                config::RootScan::Largest => Mode::Largest,
                config::RootScan::Off => Mode::Ignore,
                config::RootScan::Auto => Mode::Auto,
                config::RootScan::Ask => Mode::Ask,
                config::RootScan::All => Mode::All,
            }
        } else {
            match c.nested {
                config::NestedScan::Largest => Mode::Largest,
                config::NestedScan::Off => Mode::Ignore,
                config::NestedScan::Auto => Mode::Auto,
                config::NestedScan::Ask => Mode::Ask,
                config::NestedScan::Aggressive => Mode::Aggressive,
                config::NestedScan::All => Mode::All,
            }
        };
        let mut policy = EmbeddedPolicy::from(mode);
        if let Some(action) = self.hit_actions[usize::from(!root)] {
            policy.action = match action {
                HitAction::All => Mode::All,
                HitAction::Largest => Mode::Largest,
            };
        }
        policy
    }
    pub fn stage_plan(&self) -> Vec<smartzip_core::TaskEventKind> {
        let mut plan = Vec::new();
        for (key, reason) in self.resolved.explanation() {
            plan.push(self.decision_kind("policy", "skip", &reason, &key));
        }
        let c = self.values();
        for (stage, key, enabled) in [
            (
                "nested_discovery",
                "extraction.recursion.enabled",
                c.extraction.recursion.enabled && c.extraction.recursion.max_depth != Some(0),
            ),
            (
                "root_scan",
                "extraction.embedded.root",
                c.extraction.embedded.root != config::RootScan::Off,
            ),
            (
                "nested_scan",
                "extraction.embedded.nested",
                c.extraction.recursion.enabled
                    && c.extraction.recursion.max_depth != Some(0)
                    && c.extraction.embedded.nested != config::NestedScan::Off,
            ),
            (
                "volume_discovery",
                "extraction.volumes.auto_discover",
                c.extraction.volumes.auto_discover,
            ),
            (
                "encoding_detection",
                "extraction.encoding.mode",
                c.extraction.encoding.mode == "auto",
            ),
            (
                "nested_cleanup",
                "extraction.cleanup.nested_archives",
                c.extraction.cleanup.nested_archives != config::Cleanup::Keep,
            ),
        ] {
            plan.push(self.decision_kind(
                stage,
                if enabled { "allow" } else { "skip" },
                if enabled {
                    "enabled_by_config"
                } else {
                    "disabled_by_config"
                },
                key,
            ));
        }
        plan
    }

    pub(crate) fn emit_plan(
        &self,
        events: &crate::events::EventSink,
        task_id: &smartzip_core::TaskId,
    ) {
        use smartzip_core::{TaskEvent, TaskEventKind};
        events.push(TaskEvent {
            task_id: task_id.clone(),
            kind: TaskEventKind::Decision {
                stage: "task_policy".into(),
                action: "snapshot".into(),
                reason: "resolved_configuration".into(),
                policy_key: "defaults_version".into(),
                source: "resolved".into(),
                detail: Some(
                    serde_json::to_string(&self.resolved).expect("configuration is serializable"),
                ),
            },
        });
        for kind in self.stage_plan() {
            events.push(TaskEvent {
                task_id: task_id.clone(),
                kind,
            });
        }
    }
    fn decision_kind(
        &self,
        stage: &str,
        action: &str,
        reason: &str,
        key: &str,
    ) -> smartzip_core::TaskEventKind {
        smartzip_core::TaskEventKind::Decision {
            stage: stage.into(),
            action: action.into(),
            reason: reason.into(),
            policy_key: key.into(),
            source: self
                .resolved
                .origins
                .get(key)
                .cloned()
                .unwrap_or_else(|| config::DEFAULTS_ORIGIN.into()),
            detail: None,
        }
    }
}

pub(crate) struct PolicyEncodingPrompter<'a> {
    pub policy: &'a CompiledRunPolicy,
    pub delegate: Option<&'a dyn crate::InteractiveEncodingPrompter>,
}
#[async_trait::async_trait]
impl crate::InteractiveEncodingPrompter for PolicyEncodingPrompter<'_> {
    fn force_preview(&self) -> bool {
        self.policy.values().interaction.mode != config::InteractionMode::Never
            && self.delegate.is_some_and(|d| d.force_preview())
    }
    async fn prompt(
        &self,
        path: &std::path::Path,
        context: &crate::EncodingConfirmationContext,
    ) -> crate::EncodingConfirmationChoice {
        use crate::EncodingConfirmationChoice as Choice;
        if let Some(delegate) = self.delegate.filter(|_| self.force_preview()) {
            return delegate.prompt(path, context).await;
        }
        if self.policy.require_name_decision {
            return Choice::RequireDecision;
        }
        match self.policy.values().extraction.encoding.on_suspicious {
            config::SuspiciousEncoding::Accept => Choice::AcceptDetected,
            config::SuspiciousEncoding::Skip => Choice::SkipArchive,
            config::SuspiciousEncoding::Ask => {
                if self.policy.values().interaction.mode != config::InteractionMode::Never {
                    if let Some(delegate) = self.delegate {
                        return delegate.prompt(path, context).await;
                    }
                }
                Choice::AcceptDetected
            }
        }
    }
}
