use protocol::types::FashionInfo;
use sqlx::{Postgres, Transaction};

use super::character::load_fashions;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct InstanceId(pub i64);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FirstWear {
    pub config_id: i32,
    pub position: i32,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct WearPlan {
    pub wear: std::collections::HashSet<InstanceId>,
    pub create: Vec<FirstWear>,
}

/// 调用方持有所属角色行锁。原有实例的主键、配置和部位均不可随换装改变。
pub(crate) async fn apply_outfit(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
    mut owned: Vec<FashionInfo>,
    plan: WearPlan,
) -> Result<Vec<FashionInfo>, sqlx::Error> {
    let mut remove = Vec::new();
    let mut equip = Vec::new();
    for item in &mut owned {
        let worn = plan.wear.contains(&InstanceId(item.id));
        if item.worn != worn {
            if worn {
                equip.push(item.id);
            } else {
                remove.push(item.id);
            }
            item.worn = worn;
        }
    }
    for (ids, worn) in [(remove, false), (equip, true)] {
        if ids.is_empty() {
            continue;
        }
        let changed = sqlx::query(
            "UPDATE character_fashions SET worn = $3 WHERE character_id = $1 AND id = ANY($2) AND worn <> $3",
        )
        .bind(character_id)
        .bind(&ids)
        .bind(worn)
        .execute(&mut **tx)
        .await?;
        if changed.rows_affected() != ids.len() as u64 {
            return Err(sqlx::Error::Protocol(
                "fashion instance changed during wear".into(),
            ));
        }
    }
    for FirstWear {
        config_id,
        position,
    } in plan.create
    {
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO character_fashions (character_id, config_id, position, worn) VALUES ($1, $2, $3, TRUE) RETURNING id",
        )
        .bind(character_id)
        .bind(config_id)
        .bind(position)
        .fetch_one(&mut **tx)
        .await?;
        owned.push(FashionInfo {
            id,
            config_id,
            position,
            worn: true,
        });
    }
    // 确认值来自事务内稳定排序的回读，包括本次未穿的所有实例。
    let confirmed = load_fashions(tx, character_id).await?;
    owned.sort_unstable_by_key(|item| item.id);
    if confirmed != owned {
        return Err(sqlx::Error::Protocol(
            "persisted wardrobe differs from the wear plan".into(),
        ));
    }
    Ok(confirmed)
}
