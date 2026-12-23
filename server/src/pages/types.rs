//! Types for information pages feature.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

/// Custom deserializer for `Option<Option<T>>` that distinguishes three JSON states:
/// - field absent → `None`
/// - field present with `null` → `Some(None)`
/// - field present with value → `Some(Some(value))`
///
/// Required because serde's default behavior treats both absent and `null` as `None`.
#[allow(clippy::option_option)]
fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    // If this function is called, the field was present in the JSON
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Full page data including content.
#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct Page {
    pub id: Uuid,
    pub guild_id: Option<Uuid>,
    pub title: String,
    pub slug: String,
    pub content: String,
    pub content_hash: String,
    pub position: i32,
    pub requires_acceptance: bool,
    pub category_id: Option<Uuid>,
    /// `None` once the author was deleted.
    pub created_by: Option<Uuid>,
    /// `None` once the last editor was deleted.
    pub updated_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Page metadata for listing (without content for efficiency).
#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct PageListItem {
    pub id: Uuid,
    pub guild_id: Option<Uuid>,
    pub title: String,
    pub slug: String,
    pub position: i32,
    pub requires_acceptance: bool,
    pub category_id: Option<Uuid>,
    pub updated_at: DateTime<Utc>,
}

/// Request body for creating a new page.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreatePageRequest {
    /// Page title (required).
    pub title: String,
    /// URL-friendly slug (auto-generated from title if not provided).
    pub slug: Option<String>,
    /// Markdown content (required).
    pub content: String,
    /// Whether users must accept this page (default: false).
    pub requires_acceptance: Option<bool>,
    /// Category ID (guild pages only).
    pub category_id: Option<Uuid>,
}

/// Request body for updating an existing page.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdatePageRequest {
    /// New title (optional).
    pub title: Option<String>,
    /// New slug (optional).
    pub slug: Option<String>,
    /// New content (optional).
    pub content: Option<String>,
    /// New acceptance requirement (optional).
    pub requires_acceptance: Option<bool>,
    /// Category ID update (absent = no change, null = remove, value = set).
    /// Guild pages only.
    ///
    /// Serde deserializes the three-way distinction correctly for `Option<Option<T>>`:
    /// field missing → `None`, `"category_id": null` → `Some(None)`,
    /// `"category_id": "uuid"` → `Some(Some(uuid))`.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub category_id: Option<Option<Uuid>>,
}

/// Request body for reordering pages.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ReorderRequest {
    /// Ordered list of page IDs representing the new order.
    pub page_ids: Vec<Uuid>,
}

/// User's acceptance record for a page.
#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct PageAcceptance {
    pub user_id: Uuid,
    pub page_id: Uuid,
    /// Content hash at time of acceptance (for tracking version changes).
    pub content_hash: String,
    pub accepted_at: DateTime<Utc>,
}

/// Page audit log entry.
#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct PageAuditEntry {
    pub id: Uuid,
    pub page_id: Uuid,
    pub action: String,
    /// `None` once the person was deleted.
    pub actor_id: Option<Uuid>,
    pub previous_content_hash: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Full page revision with content.
#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct PageRevision {
    pub id: Uuid,
    pub page_id: Uuid,
    pub revision_number: i32,
    pub content: Option<String>,
    pub content_hash: Option<String>,
    pub title: Option<String>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Revision metadata for listing (without content).
#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct RevisionListItem {
    pub id: Uuid,
    pub page_id: Uuid,
    pub revision_number: i32,
    pub content_hash: Option<String>,
    pub title: Option<String>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Guild-scoped page category.
#[derive(Debug, Clone, Serialize, FromRow, utoipa::ToSchema)]
pub struct PageCategory {
    pub id: Uuid,
    pub guild_id: Uuid,
    pub name: String,
    pub position: i32,
    pub created_at: DateTime<Utc>,
}

/// Request body for creating a page category.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateCategoryRequest {
    /// Category name (max 50 characters).
    pub name: String,
}

/// Request body for updating a page category.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdateCategoryRequest {
    /// New category name (max 50 characters).
    pub name: String,
}

/// Request body for reordering categories.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ReorderCategoriesRequest {
    /// Ordered list of category IDs representing the new order.
    pub category_ids: Vec<Uuid>,
}
