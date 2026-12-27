use protocol::types::{EnchantProp, EquipmentInfo, FashionInfo, ItemInfo};
use sqlx::{PgPool, Postgres, Transaction, types::Json};

use crate::tables::{CharacterClassId, GameTables, ProfessionId, ResFashionId};

#[derive(sqlx::FromRow)]
pub(crate) struct CharacterRow {
    #[sqlx(flatten)]
    pub summary: SummaryRow,
    pub exp: i64,
    pub gold: i64,
    pub active_pet_id: i32,
}

pub(crate) async fn owns_character(
    pool: &PgPool,
    player_id: i64,
    character_id: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM characters WHERE player_id = $1 AND id = $2)")
        .bind(player_id)
        .bind(character_id)
        .fetch_one(pool)
        .await
}

/// 只取得所属父行的锁。等待在先提交后，以后续语句获取新的 READ COMMITTED 快照。
pub(crate) async fn lock_character(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
    character_id: i64,
) -> Result<bool, sqlx::Error> {
    let owned =
        sqlx::query("SELECT id FROM characters WHERE player_id = $1 AND id = $2 FOR UPDATE")
            .bind(player_id)
            .bind(character_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(owned.is_some())
}

pub(crate) async fn load_character_row(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
    character_id: i64,
) -> Result<CharacterRow, sqlx::Error> {
    sqlx::query_as::<_, CharacterRow>(
        "SELECT id, player_id, name, class_id, gender, level, exp, gold, hair_fashion_id, clothes_fashion_id, skin_fashion_id, \
         current_weapon_id, active_pet_id, profession_id FROM characters WHERE player_id = $1 AND id = $2",
    )
    .bind(player_id)
    .bind(character_id)
    .fetch_one(&mut **tx)
    .await
}

#[derive(sqlx::FromRow)]
pub(crate) struct SummaryRow {
    pub id: i64,
    pub player_id: i64,
    pub name: String,
    pub class_id: i32,
    pub gender: i32,
    pub level: i32,
    pub hair_fashion_id: i32,
    pub clothes_fashion_id: i32,
    pub skin_fashion_id: i32,
    pub current_weapon_id: i32,
    pub profession_id: i32,
}

/// 创角和核对读一起等待账号行，锁后的独立语句才能看到先前未决事务的最终结果。
pub(crate) async fn lock_roster(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
) -> Result<i32, sqlx::Error> {
    sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(player_id)
        .fetch_one(&mut **tx)
        .await?;
    query_max_character_count(&mut **tx).await
}

pub(crate) async fn load_summary_rows(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
) -> Result<Vec<SummaryRow>, sqlx::Error> {
    sqlx::query_as::<_, SummaryRow>(
        "SELECT id, player_id, name, class_id, gender, level, hair_fashion_id, clothes_fashion_id, skin_fashion_id, \
         current_weapon_id, profession_id FROM characters WHERE player_id = $1 ORDER BY id ASC",
    )
    .bind(player_id)
    .fetch_all(&mut **tx)
    .await
}

pub(crate) async fn load_worn_fashions(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[i64],
) -> Result<Vec<(i64, i32, i32)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT character_id, position, config_id FROM character_fashions \
         WHERE character_id = ANY($1) AND worn ORDER BY character_id, id",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
}

pub(crate) async fn count_characters(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM characters WHERE player_id = $1")
        .bind(player_id)
        .fetch_one(&mut **tx)
        .await
}

pub(crate) async fn insert_character(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
    req: &protocol::game::CreateCharacterReq,
    profession: ProfessionId,
    skin: ResFashionId,
) -> Result<Option<SummaryRow>, sqlx::Error> {
    sqlx::query_as::<_, SummaryRow>(
        "INSERT INTO characters (player_id, name, class_id, gender, hair_fashion_id, clothes_fashion_id, skin_fashion_id, profession_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (name) DO NOTHING \
         RETURNING id, player_id, name, class_id, gender, level, hair_fashion_id, clothes_fashion_id, skin_fashion_id, current_weapon_id, profession_id",
    )
    .bind(player_id)
    .bind(&req.name)
    .bind(req.class_id)
    .bind(req.gender)
    .bind(req.hair_id)
    .bind(req.clothes_id)
    .bind(skin.0)
    .bind(profession.0)
    .fetch_optional(&mut **tx)
    .await
}

pub(crate) const EQUIPMENT_SLOT_COUNT: i32 = 6;
pub(crate) const BAG_SLOT: i32 = -1;

pub(crate) async fn insert_empty_equipment_slots(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<(), sqlx::Error> {
    // 六个空装备位也有实例主键，配置 0 表示空位。
    let result = sqlx::query(
        "INSERT INTO equipments (owner_character_id, slot, in_bag) SELECT $1, slot, false FROM generate_series(0, $2) AS slot",
    )
    .bind(character_id)
    .bind(EQUIPMENT_SLOT_COUNT - 1)
    .execute(&mut **tx)
    .await?;
    if result.rows_affected() != EQUIPMENT_SLOT_COUNT as u64 {
        return Err(sqlx::Error::Protocol(
            "incomplete initial equipment slots".into(),
        ));
    }
    Ok(())
}

/// 只回填迁移新增的空列；已经保存但未知或跨 class 的职业必须在加载时拒绝。
pub(crate) async fn backfill_character_professions(
    pool: &PgPool,
    tables: &GameTables,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let rows = sqlx::query_as::<_, (i64, i32)>(
        "SELECT id, class_id FROM characters WHERE profession_id IS NULL FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (character_id, class_id) in rows {
        let profession = tables
            .base_profession(CharacterClassId(class_id))
            .ok_or_else(|| {
                anyhow::anyhow!("character {character_id}: class {class_id} has no base profession")
            })?;
        sqlx::query("UPDATE characters SET profession_id = $2 WHERE id = $1")
            .bind(character_id)
            .bind(profession.0)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("ALTER TABLE characters ALTER COLUMN profession_id SET NOT NULL")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// 该设置由迁移写入；缺失视为数据错误，不回退默认值。
pub(crate) async fn query_max_character_count<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
) -> Result<i32, sqlx::Error> {
    let v = sqlx::query_scalar::<_, i64>(
        "SELECT value_int FROM server_settings WHERE key = 'max_character_count'",
    )
    .fetch_one(executor)
    .await?;
    if v <= 0 {
        return Err(sqlx::Error::Protocol(
            "max_character_count must be positive".into(),
        ));
    }
    i32::try_from(v).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

pub(crate) async fn load_items(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<Vec<ItemInfo>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, i64, i32)>(
        "SELECT id, config_id, count FROM inventory_items WHERE character_id = $1 ORDER BY id",
    )
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, config_id, count)| ItemInfo {
            id,
            config_id,
            count,
        })
        .collect())
}

pub(crate) async fn load_fashions(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<Vec<FashionInfo>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, i32, i32, bool)>(
        "SELECT id, config_id, position, worn FROM character_fashions WHERE character_id = $1 ORDER BY id",
    )
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, config_id, position, worn)| FashionInfo {
            id,
            config_id,
            position,
            worn,
        })
        .collect())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredEnchantProp {
    attr_id: i32,
    value: i32,
}

#[derive(sqlx::FromRow)]
struct EquipmentRow {
    id: i64,
    config_id: i64,
    enhance_level: i32,
    refine_level: i32,
    slot: i32,
    in_bag: bool,
    enchant_props: Json<Vec<StoredEnchantProp>>,
}

pub(crate) async fn load_equipments(
    tx: &mut Transaction<'_, Postgres>,
    character_id: i64,
) -> Result<Vec<EquipmentInfo>, sqlx::Error> {
    let rows = sqlx::query_as::<_, EquipmentRow>(
        "SELECT id, config_id, enhance_level, refine_level, slot, in_bag, enchant_props_json::json AS enchant_props \
         FROM equipments WHERE owner_character_id = $1 ORDER BY id",
    )
    .bind(character_id)
    .fetch_all(&mut **tx)
    .await?;
    // 协议只传 slot。表默认 (-1, false) 也表示未装备，显式在包中却占槽则无法无歧义地表达。
    if let Some(row) = rows.iter().find(|row| row.in_bag && row.slot != BAG_SLOT) {
        return Err(sqlx::Error::Protocol(format!(
            "bag equipment {} has conflicting slot {}",
            row.id, row.slot
        )));
    }
    Ok(rows
        .into_iter()
        .map(|row| EquipmentInfo {
            id: row.id,
            config_id: row.config_id,
            enhance_level: row.enhance_level,
            refine_level: row.refine_level,
            slot: row.slot,
            enchant_props: row
                .enchant_props
                .0
                .into_iter()
                .map(|attr| EnchantProp {
                    attr_id: attr.attr_id,
                    value: attr.value,
                })
                .collect(),
        })
        .collect())
}
