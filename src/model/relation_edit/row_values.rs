use std::{collections::BTreeMap, fmt, ops::Index, sync::Arc};

use crate::db::{RelationPreview, value::CellValue};

// Two snapshots can diverge after cloning. A per-row increment would give
// both branches the same revision for different edits.
fn next_revision() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Immutable row storage. The index belongs to the original preview even when
/// other rows are inserted or removed in the editor.
#[derive(Clone)]
enum Base {
    Preview(Arc<RelationPreview>, usize),
    Owned(Arc<Vec<CellValue>>),
}

/// A row as seen by the grid. Only edited cells need separate storage.
/// Transaction snapshots share both the base and any existing overrides.
#[derive(Clone)]
pub struct RowValues {
    base: Base,
    pub(super) revision: u64,
    overrides: Option<Arc<BTreeMap<usize, Arc<CellValue>>>>,
}

impl From<Vec<CellValue>> for RowValues {
    fn from(values: Vec<CellValue>) -> Self {
        Self {
            base: Base::Owned(Arc::new(values)),
            overrides: None,
            revision: next_revision(),
        }
    }
}

impl RowValues {
    pub(super) fn from_preview(preview: &Arc<RelationPreview>, index: usize) -> Self {
        Self {
            base: Base::Preview(Arc::clone(preview), index),
            overrides: None,
            revision: next_revision(),
        }
    }

    fn base(&self) -> &[CellValue] {
        match &self.base {
            Base::Preview(preview, index) => {
                &preview
                    .result
                    .result_sets
                    .last()
                    .expect("the editor only references rows of an existing result set")
                    .rows[*index]
            }
            Base::Owned(values) => values,
        }
    }

    pub fn len(&self) -> usize {
        self.base().len()
    }

    pub fn is_empty(&self) -> bool {
        self.base().is_empty()
    }

    pub fn get(&self, column: usize) -> Option<&CellValue> {
        self.overrides
            .as_ref()
            .and_then(|cells| cells.get(&column))
            .map(Arc::as_ref)
            .or_else(|| self.base().get(column))
    }

    pub fn first(&self) -> Option<&CellValue> {
        self.get(0)
    }

    pub fn last(&self) -> Option<&CellValue> {
        self.get(self.len().checked_sub(1)?)
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &CellValue> + ExactSizeIterator {
        (0..self.len()).map(|column| &self[column])
    }

    pub fn to_vec(&self) -> Vec<CellValue> {
        self.iter().cloned().collect()
    }

    /// History stores the previous override. None always resolves to the
    /// immutable base, which may predate a commit of the current values.
    pub(super) fn edit(
        &mut self,
        column: usize,
        value: Arc<CellValue>,
    ) -> Option<Option<Arc<CellValue>>> {
        let mut previous = (self.base().get(column)? != value.as_ref()).then_some(value);
        self.swap_override(column, &mut previous);
        Some(previous)
    }

    pub(super) fn swap_override(&mut self, column: usize, value: &mut Option<Arc<CellValue>>) {
        self.revision = next_revision();
        *value = if let Some(new) = value.take() {
            Arc::make_mut(self.overrides.get_or_insert_with(Arc::default)).insert(column, new)
        } else if let Some(cells) = &mut self.overrides {
            let old = Arc::make_mut(cells).remove(&column);
            if cells.is_empty() {
                self.overrides = None;
            }
            old
        } else {
            None
        };
    }
}

impl Index<usize> for RowValues {
    type Output = CellValue;

    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("row column out of bounds")
    }
}

impl PartialEq for RowValues {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl PartialEq<Vec<CellValue>> for RowValues {
    fn eq(&self, other: &Vec<CellValue>) -> bool {
        self.iter().eq(other)
    }
}

impl fmt::Debug for RowValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}
