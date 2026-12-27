use std::collections::HashSet;

use anyhow::{bail, ensure};
use mlua::{Table, Value};

use super::GameTables;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct StoryId(i64);

#[derive(Debug, Default)]
pub(super) struct StoryCatalog(HashSet<StoryId>);

impl StoryCatalog {
    pub(super) fn parse(rows: &[Table]) -> anyhow::Result<Self> {
        let mut ids = HashSet::new();
        for row in rows {
            // 故事 ID 可超过 int32，不能用集合 ID 或步骤 ID 判断完成记录。
            let Value::Integer(id) = row.raw_get("id")? else {
                bail!("expected integer story id");
            };
            ensure!(id > 0, "invalid story id {id}");
            ensure!(ids.insert(StoryId(id)), "duplicate story id {id}");
        }
        ensure!(!ids.is_empty(), "other_story table is empty");
        Ok(Self(ids))
    }

    #[cfg(test)]
    pub(super) fn sample() -> Self {
        Self([StoryId(1001), StoryId(10_001_010_101)].into())
    }
}

impl GameTables {
    /// 完成消息只核对配置身份，不签发房间、任务或播放资格。
    pub(crate) fn known_story(&self, id: i64) -> bool {
        self.stories.0.contains(&StoryId(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::read_rows;

    #[test]
    fn story_configuration_requires_distinct_positive_64_bit_ids() {
        let lua = mlua::Lua::new();
        let parse =
            |text: &str| StoryCatalog::parse(&read_rows(&lua.load(text).eval().unwrap()).unwrap());
        for malformed in [
            "{}",
            "{{}}",
            "{{id=0}}",
            "{{id=-1}}",
            "{{id='1001'}}",
            "{{id=1.5}}",
            "{{id=1},{id=1}}",
        ] {
            assert!(parse(malformed).is_err(), "accepted {malformed}");
        }
        let ids = parse("{{id=1},{id=4294967297}}").unwrap();
        assert_eq!(ids.0.len(), 2);
    }
}
