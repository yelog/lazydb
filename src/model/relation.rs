#![allow(clippy::get_first)]

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

use super::pagination::{PageRequest, PageSize, ResultPagination};
use super::relation_edit::RelationEditSession;
use super::transaction::TransactionState;
use super::{data_query::DataQueryOptions, data_query::DataQueryState, tab::DataGridState};
use crate::db::{
    RelationPreview,
    catalog::{CatalogId, CatalogKind, QualifiedName, RelationDdl},
    mongodb::types::MongoDocument,
};
use crate::identity::ConnectionIdentity;
use crate::model::execution_target::ExecutionTarget;
use crate::profile::CatalogScope;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RelationKey {
    pub profile_id: Uuid,
    pub object_id: CatalogId,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationView {
    #[default]
    Data,
    Ddl,
}

pub type RelationPreviewOptions = DataQueryOptions;
pub type RelationQueryInput = crate::model::data_query::DataQueryInput;
pub type RelationQueryState = DataQueryState;

pub fn automatic_relation_column_widths(result: &crate::db::query::ResultSet) -> Vec<u16> {
    result
        .columns
        .iter()
        .enumerate()
        .map(|(column_index, column)| {
            let header = crate::security::sanitize_terminal_text(&column.name);
            let mut width = UnicodeWidthStr::width(header.as_str());
            for row in &result.rows {
                if width >= 38 {
                    break;
                }
                if let Some(value) = row.get(column_index) {
                    width = width.max(UnicodeWidthStr::width(value.display_text(40).as_str()));
                }
            }
            (width + 2).clamp(6, 40) as u16
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RelationRequestKind {
    Preview,
    Ddl,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RelationRequest {
    pub tab_id: Uuid,
    pub console_id: Uuid,
    pub tab_generation: u64,
    pub request_id: u64,
    pub connection: ConnectionIdentity,
    pub relation: RelationKey,
    pub kind: RelationRequestKind,
    pub scope: CatalogScope,
    pub options: RelationPreviewOptions,
    pub page: PageRequest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelationSnapshotProvenance {
    Live,
    OfflineSnapshot,
    ProfileDeletedSnapshot,
    OutOfScopeSnapshot,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotAttribution {
    pub connection: ConnectionIdentity,
    pub profile_id: Uuid,
    pub scope: CatalogScope,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OwnedSnapshot<T> {
    pub value: std::sync::Arc<T>,
    pub attribution: SnapshotAttribution,
}

impl<T> OwnedSnapshot<T> {
    pub fn new(value: T, connection: ConnectionIdentity, scope: CatalogScope) -> Self {
        Self {
            value: std::sync::Arc::new(value),
            attribution: SnapshotAttribution {
                connection,
                profile_id: connection.profile_id,
                scope,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum RelationLoad<T> {
    Empty,
    Loading {
        request: RelationRequest,
        previous: Option<OwnedSnapshot<T>>,
    },
    Ready(OwnedSnapshot<T>),
    Failed {
        message: String,
        previous: Option<OwnedSnapshot<T>>,
    },
    Cancelled {
        previous: Option<OwnedSnapshot<T>>,
    },
}

pub type RelationPreviewLoad = RelationLoad<RelationPreview>;
pub type RelationDdlLoad = RelationLoad<RelationDdl>;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum RelationPreparation {
    #[default]
    Idle,
    WaitingForSession {
        target: ExecutionTarget,
    },
    ResolvingIdentity,
    Failed {
        message: String,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DdlViewportState {
    pub row_offset: usize,
    pub column_offset: usize,
    pub visible_rows: usize,
    pub visible_columns: usize,
    pub total_rows: usize,
    pub max_line_width: usize,
}

impl DdlViewportState {
    pub fn max_row_offset(&self) -> usize {
        self.total_rows.saturating_sub(self.visible_rows)
    }

    pub fn max_column_offset(&self) -> usize {
        self.max_line_width.saturating_sub(self.visible_columns)
    }

    pub fn clamp(&mut self) {
        self.row_offset = self.row_offset.min(self.max_row_offset());
        self.column_offset = self.column_offset.min(self.max_column_offset());
    }
}

#[derive(Clone, Debug, PartialEq)]
// The action queue already boxes the whole snapshot. Boxing the common
// preview variant again would add a second allocation to every page load.
#[allow(clippy::large_enum_variant)]
pub enum RelationSnapshot {
    Preview(RelationPreview),
    Ddl(Box<RelationDdl>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RelationDescriptor {
    pub key: RelationKey,
    pub qualified_name: QualifiedName,
    pub kind: CatalogKind,
    pub title: String,
}

impl RelationDescriptor {
    /// Describes a MongoDB collection as a relation so it reuses the relation
    /// tab. MongoDB has no SQL catalog entry, so the descriptor is derived from
    /// the namespace itself: the native path is `[database, collection]` and the
    /// collection is addressed as a table.
    pub fn mongodb_collection(
        profile_id: Uuid,
        namespace: &crate::db::mongodb::types::MongoNamespace,
    ) -> Option<Self> {
        let collection = namespace.collection.clone()?;
        Some(Self {
            key: RelationKey {
                profile_id,
                object_id: CatalogId::new(
                    profile_id,
                    CatalogKind::Table,
                    [namespace.database.clone(), collection.clone()],
                ),
            },
            qualified_name: QualifiedName {
                database: Some(namespace.database.clone()),
                schema: None,
                object: collection.clone(),
            },
            kind: CatalogKind::Table,
            title: collection,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelationTab {
    pub id: Uuid,
    pub ddl_editor_id: Uuid,
    pub generation: u64,
    pub next_request_id: u64,
    pub descriptor: RelationDescriptor,
    pub view: RelationView,
    pub data: RelationPreviewLoad,
    pub ddl: RelationDdlLoad,
    pub ddl_viewport: DdlViewportState,
    pub pagination: ResultPagination,
    pub short_page_offsets: super::pagination::ShortPageOffsets,
    /// Only an accepted DATA snapshot changes the grid width cache key.
    pub data_revision: u64,
    pub(crate) loaded_request: Option<Box<RelationRequest>>,
    pub grid: DataGridState,
    pub query: RelationQueryState,
    /// A relationship jump stays separate from ordinary tabs after its filter is cleared.
    pub(crate) session_only: bool,
    pub related: Option<std::sync::Arc<super::related_rows::RelatedFilter>>,
    pub(crate) clear_related_request: Option<u64>,
    pub(crate) related_origin: Option<Box<super::navigation::WorkspaceLocation>>,
    pub edit: Option<RelationEditSession>,
    /// The BSON documents behind the DATA grid rows of a MongoDB collection, in
    /// grid order. The grid only keeps the mapped `CellValue`s, so the modal
    /// edits these originals instead of reconstructing a document from cells.
    pub mongodb_documents: Option<Vec<MongoDocument>>,
    /// MongoDB structure inference is derived from the current DATA-page
    /// snapshot and must be recomputed after that page changes.
    pub ddl_refresh_needed: bool,
    pub transaction_state: TransactionState,
    pub transaction_generation: u64,
    pub transaction_snapshot: Option<RelationEditSession>,
    pub transaction_review_sql: Option<String>,
    pub stale_native_identity: bool,
    /// Transient work required before a DATA/DDL request can be issued.
    /// This is deliberately not part of workspace persistence.
    pub preparation: RelationPreparation,
}

impl RelationTab {
    pub fn invalidated_by_catalog_mutation(
        &self,
        impact: &crate::db::catalog_mutation::CatalogMutationImpact,
    ) -> bool {
        if self.descriptor.key.profile_id != impact.old_object_id.profile_id() {
            return false;
        }
        if impact.owning_relation_id.as_ref() == Some(&self.descriptor.key.object_id)
            || impact.old_object_id == self.descriptor.key.object_id
        {
            return true;
        }
        let name = &self.descriptor.qualified_name;
        impact.namespace.schema.as_ref().is_some_and(|schema| {
            schema.native_path.get(0) == name.database.as_ref()
                && schema.native_path.get(1) == name.schema.as_ref()
        }) || impact.namespace.schema.is_none()
            && impact
                .namespace
                .database
                .as_ref()
                .is_some_and(|database| database.native_path.first() == name.database.as_ref())
    }

    pub fn invalidate_catalog_mutation(&mut self, native_identity_changed: bool) {
        self.data = mutation_stale(std::mem::replace(&mut self.data, RelationLoad::Empty));
        self.ddl = mutation_stale(std::mem::replace(&mut self.ddl, RelationLoad::Empty));
        self.mongodb_documents = None;
        self.ddl_refresh_needed = true;
        self.stale_native_identity |= native_identity_changed;
    }

    pub fn invalidate_deleted_catalog_object(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.transaction_generation = self.transaction_generation.saturating_add(1);
        self.preparation = RelationPreparation::Idle;
        self.data = mutation_stale(std::mem::replace(&mut self.data, RelationLoad::Empty));
        self.ddl = mutation_stale(std::mem::replace(&mut self.ddl, RelationLoad::Empty));
        self.mongodb_documents = None;
        self.ddl_refresh_needed = true;
        self.stale_native_identity = true;
    }

    pub fn rebind_descriptor(&mut self, descriptor: RelationDescriptor, stale_edits: bool) {
        self.descriptor = descriptor;
        self.generation = self.generation.saturating_add(1);
        self.preparation = RelationPreparation::Idle;
        self.data = mutation_stale(std::mem::replace(&mut self.data, RelationLoad::Empty));
        self.ddl = mutation_stale(std::mem::replace(&mut self.ddl, RelationLoad::Empty));
        self.mongodb_documents = None;
        self.ddl_refresh_needed = true;
        self.stale_native_identity = stale_edits;
        if stale_edits {
            self.transaction_generation = self.transaction_generation.saturating_add(1);
        }
    }
    pub fn provenance(
        &self,
        view: RelationView,
        active: Option<ConnectionIdentity>,
        profile: Option<&crate::profile::ConnectionProfile>,
    ) -> Option<RelationSnapshotProvenance> {
        let snapshot_connection = match view {
            RelationView::Data => relation_snapshot(&self.data)?.attribution.connection,
            RelationView::Ddl => relation_snapshot(&self.ddl)?.attribution.connection,
        };
        let Some(profile) = profile else {
            return Some(RelationSnapshotProvenance::ProfileDeletedSnapshot);
        };
        let in_scope = profile.kind == crate::profile::DatabaseKind::MongoDb
            || self
                .descriptor
                .qualified_name
                .database
                .as_deref()
                .is_none_or(|database| profile.catalog_scope.allows_database(database))
                && self
                    .descriptor
                    .qualified_name
                    .schema
                    .as_deref()
                    .is_none_or(|schema| {
                        self.descriptor
                            .qualified_name
                            .database
                            .as_deref()
                            .is_none_or(|database| {
                                profile.catalog_scope.allows_schema(database, schema)
                            })
                    });
        if !in_scope {
            Some(RelationSnapshotProvenance::OutOfScopeSnapshot)
        } else if active == Some(snapshot_connection) {
            Some(RelationSnapshotProvenance::Live)
        } else {
            Some(RelationSnapshotProvenance::OfflineSnapshot)
        }
    }
}

fn mutation_stale<T>(load: RelationLoad<T>) -> RelationLoad<T> {
    let previous = match load {
        RelationLoad::Ready(snapshot) => Some(snapshot),
        RelationLoad::Loading { previous, .. }
        | RelationLoad::Failed { previous, .. }
        | RelationLoad::Cancelled { previous } => previous,
        RelationLoad::Empty => None,
    };
    RelationLoad::Failed {
        message: "Catalog mutation invalidated this snapshot".into(),
        previous,
    }
}

pub(crate) fn relation_snapshot<T>(load: &RelationLoad<T>) -> Option<&OwnedSnapshot<T>> {
    match load {
        RelationLoad::Ready(snapshot) => Some(snapshot),
        RelationLoad::Loading { previous, .. }
        | RelationLoad::Failed { previous, .. }
        | RelationLoad::Cancelled { previous } => previous.as_ref(),
        RelationLoad::Empty => None,
    }
}

impl RelationTab {
    pub fn new(title: impl Into<String>) -> Self {
        let title = title.into();
        let profile_id = Uuid::nil();
        let object_id = CatalogId::new(profile_id, CatalogKind::Table, [title.clone()]);
        Self::with_descriptor(
            RelationDescriptor {
                key: RelationKey {
                    profile_id,
                    object_id,
                },
                qualified_name: QualifiedName {
                    database: None,
                    schema: None,
                    object: title.clone(),
                },
                kind: CatalogKind::Table,
                title,
            },
            RelationView::Data,
        )
    }

    pub fn with_descriptor(descriptor: RelationDescriptor, view: RelationView) -> Self {
        Self {
            id: Uuid::new_v4(),
            ddl_editor_id: Uuid::new_v4(),
            generation: 0,
            next_request_id: 1,
            descriptor,
            view,
            data: RelationLoad::Empty,
            ddl: RelationLoad::Empty,
            ddl_viewport: DdlViewportState::default(),
            pagination: ResultPagination::from_page(PageRequest::first(PageSize::default()), 0),
            short_page_offsets: Default::default(),
            data_revision: 0,
            loaded_request: None,
            grid: DataGridState::default(),
            session_only: false,
            related: None,
            clear_related_request: None,
            related_origin: None,
            query: RelationQueryState {
                capability: crate::model::data_query::DataQueryCapability::Relation,
                ..RelationQueryState::default()
            },
            edit: None,
            mongodb_documents: None,
            ddl_refresh_needed: true,
            transaction_state: TransactionState::Idle,
            transaction_generation: 0,
            transaction_snapshot: None,
            transaction_review_sql: None,
            stale_native_identity: false,
            preparation: RelationPreparation::Idle,
        }
    }

    pub fn restored(id: Uuid, descriptor: RelationDescriptor, view: RelationView) -> Self {
        let mut tab = Self::with_descriptor(descriptor, view);
        tab.id = id;
        tab
    }

    pub fn title(&self) -> &str {
        &self.descriptor.title
    }
}
