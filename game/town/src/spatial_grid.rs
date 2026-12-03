use std::collections::{HashMap, HashSet};

use protocol::types::TownVec3;

/// 单元边长等于 AOI 进入半径；查询相邻九格即可覆盖全部新订阅候选。
pub(crate) struct SpatialGrid {
    cell_size: i64,
    cells: HashMap<(i64, i64), HashSet<i64>>,
}

impl SpatialGrid {
    pub(crate) fn new(cell_size: i64) -> Self {
        assert!(cell_size > 0, "grid cell size must be greater than 0");
        Self {
            cell_size,
            cells: HashMap::new(),
        }
    }

    fn cell(&self, position: &TownVec3) -> (i64, i64) {
        (
            i64::from(position.x).div_euclid(self.cell_size),
            i64::from(position.z).div_euclid(self.cell_size),
        )
    }

    pub(crate) fn insert(&mut self, player_id: i64, position: &TownVec3) {
        self.cells
            .entry(self.cell(position))
            .or_default()
            .insert(player_id);
    }

    pub(crate) fn remove(&mut self, player_id: i64, position: &TownVec3) {
        let cell = self.cell(position);
        let members = self.cells.get_mut(&cell).expect("player cell must exist");
        members.remove(&player_id);
        if members.is_empty() {
            self.cells.remove(&cell);
        }
    }

    pub(crate) fn move_player(&mut self, player_id: i64, from: &TownVec3, to: &TownVec3) {
        if self.cell(from) != self.cell(to) {
            self.remove(player_id, from);
            self.insert(player_id, to);
        }
    }

    pub(crate) fn candidates(&self, position: &TownVec3) -> impl Iterator<Item = i64> + '_ {
        let (x, z) = self.cell(position);
        (-1..=1).flat_map(move |dx| {
            (-1..=1).flat_map(move |dz| {
                self.cells
                    .get(&(x + dx, z + dz))
                    .into_iter()
                    .flatten()
                    .copied()
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(x: i32, z: i32) -> TownVec3 {
        TownVec3 { x, y: 0, z }
    }

    #[test]
    fn queries_adjacent_cells_on_both_sides_of_zero_and_reclaims_empty_cells() {
        let mut grid = SpatialGrid::new(10_000);
        let positions = [
            (100, position(-1, -1)),
            (101, position(0, 0)),
            (102, position(10_000, -10_000)),
            (103, position(50_000, 0)),
        ];
        for (id, pos) in &positions {
            grid.insert(*id, pos);
        }
        assert_eq!(grid.cell(&position(-1, -1)), (-1, -1));
        assert_eq!(grid.cell(&position(-10_000, -10_001)), (-1, -2));
        assert_eq!(
            grid.candidates(&position(0, 0)).collect::<HashSet<_>>(),
            HashSet::from([100, 101, 102])
        );
        grid.move_player(100, &position(-1, -1), &position(50_001, 1));
        assert_eq!(
            grid.candidates(&position(0, 0)).collect::<HashSet<_>>(),
            HashSet::from([101, 102])
        );
        assert_eq!(
            grid.candidates(&position(50_000, 0))
                .collect::<Vec<_>>()
                .len(),
            2
        );
        grid.move_player(100, &position(50_001, 1), &position(50_002, 2));
        assert_eq!(
            grid.candidates(&position(50_000, 0))
                .collect::<Vec<_>>()
                .len(),
            2
        );
        grid.remove(100, &position(50_002, 2));
        for (id, pos) in positions.into_iter().skip(1) {
            grid.remove(id, &pos);
        }
        assert!(grid.cells.is_empty());
    }

    #[test]
    fn sparse_query_excludes_distant_population() {
        let mut grid = SpatialGrid::new(10_000);
        grid.insert(1, &position(0, 0));
        for id in 2..=1000 {
            grid.insert(id, &position(id as i32 * 100_000, 0));
        }
        assert_eq!(
            grid.candidates(&position(0, 0)).collect::<Vec<_>>(),
            vec![1]
        );
    }
}
