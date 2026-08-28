//! Public boundary and hostile-provider pins for ENV restore.

use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_verbs::{
    restore_env, EnvApplyOutcome, EnvRestoreOutcome, EnvRestoreProvider, EnvRestoreRequest,
};

struct Provider;

impl EnvRestoreProvider for Provider {
    fn name(&self) -> &str {
        "process"
    }

    fn scope(&self) -> &str {
        "process"
    }

    fn can_write(&self) -> bool {
        true
    }

    fn apply(&self, patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        Ok(EnvApplyOutcome {
            applied: patch.len() as i64,
            patch: patch.clone(),
            note: None,
        })
    }
}

#[test]
fn frozen_restore_env_public_surface_compiles() {
    let provider = Provider;
    let providers: [&dyn EnvRestoreProvider; 1] = [&provider];
    let request = EnvRestoreRequest {
        reference: None,
        lanes: None,
        scopes: None,
        providers: &providers,
        key_provider: None,
        dry_run: true,
    };
    let _: Option<&str> = request.reference;
    let _: Option<&[String]> = request.lanes;
    let _: Option<&[String]> = request.scopes;
    let _: &[&dyn EnvRestoreProvider] = request.providers;
    let _: bool = request.dry_run;
    assert_eq!(provider.name(), "process");
    assert_eq!(provider.scope(), "process");
    assert!(provider.can_write());

    let _: fn(
        &checkpoint_history::store::StoreReader,
        &EnvRestoreRequest<'_>,
    ) -> Result<EnvRestoreOutcome, CheckpointError> = restore_env;
}

#[test]
fn provider_scope_is_an_independent_authority_fact() {
    let provider = Provider;
    assert_eq!(provider.name(), "process");
    assert_eq!(provider.scope(), "process");
    let patch = JsonObject::new();
    let receipt = provider.apply(&patch, provider.scope()).unwrap();
    assert_eq!(receipt.applied, 0);
    assert!(receipt.patch.is_empty());
    assert_eq!(receipt.note, None);
}
