use std::sync::Arc;

use gateway_plugin_sdk::client::{AuthorError, ComposedPlugin, Empty, PluginBuilder, TypedReply, methods};

use crate::{
    cli,
    config::PluginConfig,
    management,
    manifest::AUTHOR_MANIFEST_BYTES,
    service::QuotaEngine,
};

pub fn plugin_with_config(config: PluginConfig) -> Result<ComposedPlugin, AuthorError> {
    let engine = Arc::new(QuotaEngine::new(config));

    let scheduler_engine = Arc::clone(&engine);
    let observer_engine = Arc::clone(&engine);
    let maintenance_engine = Arc::clone(&engine);
    let management_engine = Arc::clone(&engine);
    let cli_engine = Arc::clone(&engine);

    PluginBuilder::from_json(AUTHOR_MANIFEST_BYTES)?
        .on(methods::SCHEDULE_ACCOUNT, move |call| {
            let engine = Arc::clone(&scheduler_engine);
            async move {
                let decision = engine.handle_schedule(&call.host, call.request).await?;
                Ok(TypedReply::new(decision))
            }
        })?
        .on(methods::OBSERVE, move |call| {
            let engine = Arc::clone(&observer_engine);
            async move {
                engine.handle_observe(&call.host, call.request).await?;
                Ok(TypedReply::new(Empty {}))
            }
        })?
        .on(methods::RECONCILE, move |call| {
            let engine = Arc::clone(&maintenance_engine);
            async move {
                let _ = engine.handle_reconcile(&call.host, None).await?;
                Ok(TypedReply::new(Empty {}))
            }
        })?
        .management(management::registration(), move |call| {
            let engine = Arc::clone(&management_engine);
            async move { management::handle(&engine, call).await }
        })?
        .command_line(cli::registration(), move |call| {
            let engine = Arc::clone(&cli_engine);
            async move { cli::handle(&engine, call).await }
        })?
        .build()
}

pub fn plugin() -> Result<ComposedPlugin, AuthorError> {
    plugin_with_config(PluginConfig::default())
}
