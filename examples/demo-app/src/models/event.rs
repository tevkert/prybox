use laravel::model::model;
use laravel::time::Timestamp;

/// An analytics event, stored on the `reporting` connection.
#[model(connection = "reporting")]
pub struct Event {
    pub id: i64,
    pub name: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}
