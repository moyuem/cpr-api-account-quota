use cpr_api_account_quota::{PLUGIN_ID, config::PluginConfig, manifest, plugin_with_config};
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

    // - Scheduling：调度只读内存快照，显式声明默认的 2 秒，冷启动加载另有 0.8 秒总时限
    // - Observation：越过阈值时需复核账号、停用分派（10 秒超时）并写入标记，须大于分派超时
    // - Maintenance：全量对账；单个账号探测限时 40 秒、每轮最多 3 个
    // - Management / CommandLine：管理页全量同步不含探测；CLI 全量同步可能覆盖大量账号
    session.set_call_budgets(CallBudgets::from([
        (Stage::Scheduling, 2_000),
        (Stage::Observation, 20_000),
        (Stage::Maintenance, 300_000),
        (Stage::Management, 120_000),
        (Stage::CommandLine, 300_000),
    ]))?;

    session.run(plugin_with_config(config)?).await?;
    Ok(())
}
