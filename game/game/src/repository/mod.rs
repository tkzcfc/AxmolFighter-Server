pub(crate) mod character;
pub(crate) mod progress;
pub(crate) mod skills;

/// 从数据库序列取下一个战斗 id：跨重启、跨 game 实例唯一。
pub(crate) async fn next_battle_id(pool: &sqlx::PgPool) -> Result<u32, sqlx::Error> {
    let id = sqlx::query_scalar::<_, i64>("SELECT nextval('battle_ids')")
        .fetch_one(pool)
        .await?;
    u32::try_from(id).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}
