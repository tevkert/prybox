use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("books", |table| {
            table.id();
            table.foreign_id("user_id").constrained().cascade_on_delete();
            table.string("title");
            table.string("isbn").nullable();
            table.integer("pages").default(0);
            table.integer("reindex_count").default(0);
            table.timestamp("published_at").nullable();
            table.timestamps();
        })
        .await
}
