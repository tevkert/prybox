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

/// Only test builds of the library have this factory, so `discover!()` leaves it out of others.
#[cfg(test)]
#[laravel::model::factory(Event)]
pub struct EventFactory;

#[cfg(test)]
impl EventFactory {
    fn definition(fake: &mut laravel::model::Faker) -> impl laravel::model::IntoCreate<Event> {
        laravel::model::create!(Event { name: fake.word() })
    }
}
