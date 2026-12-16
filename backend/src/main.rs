use cpr_api_account_quota::{
    PLUGIN_ID, config::PluginConfig, manifest, plugin_with_config,
};
use gateway_plugin_sdk::{
    CallBudgets, Stage,
    client::{PluginSession, SessionConfig, SessionError},
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // stdin/stdout 是 RPC v7 协议通道，整个进程严禁向 stdout 打印任何内容
    let mut session = PluginSession::accept(
        tokio::io::stdin(),
        tokio::io::stdout(),
        SessionConfig::default(),
    )
    .await?;

    let expected_manifest = manifest()?;
    if session.handshake().plugin_id != PLUGIN_ID
        || session.handshake().contributes != expected_manifest.contributes
    {
        return Err(SessionError::Handshake.into());
    }

    let config = PluginConfig::from_handshake_value(&session.handshake().configuration)
        .map_err(|_| SessionError::Configuration)?;

    // 维护对账扫描可能覆盖大量 API 账号；观察事件在触顶时会发起状态写库与停用分派
    session.set_call_budgets(CallBudgets::from([
        (Stage::Maintenance, 300_000),
        (Stage::Management, 60_000),
        (Stage::Observation, 5_000),
    ]))?;

    session.run(plugin_with_config(config)?).await?;
    Ok(())
}
