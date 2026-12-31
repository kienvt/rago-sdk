#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod injection;
pub mod leak;
pub mod mask_vault;
#[cfg(feature = "ml-guard")]
pub mod ml_guard;
pub mod normalizer;
pub mod stream;
pub mod utf8;

pub use injection::{InjectionGuard, InjectionVerdict};
pub use leak::{
    CanaryGuard, IdentityScrubMode, ModelIdentityScrubber, NgramLeakGuard, ScrubAction,
    ScrubOutcome, remove_public_markers, strip_public_sections,
};
pub use mask_vault::{
    DEFAULT_REDACTION_TEXT, MaskVault, MaskVaultSnapshot, UnmaskPolicy, derive_legacy_vault_key,
    derive_vault_key, luhn_valid, redact_sensitive_json, shannon_entropy, vault_key_configured,
};
#[cfg(feature = "ml-guard")]
pub use ml_guard::{
    MlClassifier, MlGuardConfig, MlInjectionGuard, MlVerdict, OnnxInjectionClassifier,
    softmax_probability,
};
pub use normalizer::{NormalizedText, Normalizer};
pub use stream::{GuardedSession, GuardianConfig, IngressResult};
pub use utf8::{ceil_char_boundary, floor_char_boundary, split_holdback, tail_within_bytes};
