pub(crate) mod character;
pub(crate) mod fashion;
pub(crate) mod pets;
pub(crate) mod progress;
pub(crate) mod pve_result;
pub(crate) mod skills;
pub(crate) mod story;
pub(crate) mod transfer_completion;

/// 从数据库序列取下一个战斗 id：跨重启、跨 game 实例唯一。
pub(crate) async fn next_battle_id(pool: &sqlx::PgPool) -> Result<u32, sqlx::Error> {
    let id = sqlx::query_scalar::<_, i64>("SELECT nextval('battle_ids')")
        .fetch_one(pool)
        .await?;
    u32::try_from(id).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}
