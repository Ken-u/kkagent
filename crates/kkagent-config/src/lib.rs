pub mod loader;
pub mod migrate;
pub mod model_capability;
pub mod plugin_policy;
pub mod schema;
/// No-op outside test binaries that opt in via `install_test_home!`.
pub mod test_isolation;
pub mod toolchain;
pub mod trust_review;
pub mod workspace_instructions;
pub mod workspace_trust;

pub use loader::*;
pub use migrate::{
    atomic_write_with_backup, migrate_config_file, migrate_model_token, migrate_plugin_manifests,
    preview_migration, take_startup_notices, MigrationPreview, CONFIG_SCHEMA_VERSION,
    CONFIG_SCHEMA_VERSION_KEY,
};
pub use model_capability::ModelCapability;
pub use schema::*;
pub use toolchain::{
    builtin_deny_patterns, ResolvedToolchainProfile, ToolchainConfig, ToolchainProfileConfig,
};
pub use trust_review::{
    abbreviated_paths, discover_external_git_metadata, discover_git_trust,
    global_config_needs_review, metadata_needs_review, plan_review, GitTrustDiscovery,
    TrustQuestion, TrustQuestionKind, WorkspaceTrustReview,
};
pub use workspace_instructions::{
    discover_workspace_instructions, load_workspace_instruction, InjectedInstruction,
    InstructionSource, INSTRUCTION_CANDIDATES, MAX_INSTRUCTION_CHARS,
};
pub use workspace_trust::{
    canonicalize_workspace_trust, git_environment, git_metadata_accessible, workspace_trust_path,
    WorkspaceTrust, WorkspaceTrustStore,
};

// Keep this crate's own tests out of the real ~/.kkagent home.
crate::install_test_home!();
