// TypeORM (over node-postgres) against Chronos: `synchronize` makes the tables from the entities (it reads the
// catalog to see what exists), then typed columns, a relation, a transaction, a query builder and a unique
// violation's code.
import "reflect-metadata";
import assert from "node:assert/strict";
import { DataSource, EntitySchema } from "typeorm";

const url = process.env.CHRONOS_URL ?? "postgres://tester@127.0.0.1:5433/main";

const Author = new EntitySchema({
  name: "Author",
  tableName: "drv_typeorm_author",
  columns: {
    id: { type: "int", primary: true, generated: "increment" },
    email: { type: "text", unique: true },
    score: { type: "numeric", precision: 10, scale: 2, nullable: true },
    active: { type: "boolean", default: true },
    joined: { type: "timestamptz", nullable: true },
    meta: { type: "jsonb", nullable: true },
  },
  relations: { posts: { type: "one-to-many", target: "Post", inverseSide: "author" } },
});
const Post = new EntitySchema({
  name: "Post",
  tableName: "drv_typeorm_post",
  columns: {
    id: { type: "int", primary: true, generated: "increment" },
    title: { type: "text" },
  },
  relations: { author: { type: "many-to-one", target: "Author", joinColumn: { name: "author_id" }, onDelete: "CASCADE" } },
});

const db = new DataSource({ type: "postgres", url, entities: [Author, Post], synchronize: false, logging: false });
await db.initialize();
await db.query("drop table if exists drv_typeorm_post");
await db.query("drop table if exists drv_typeorm_author");
await db.synchronize();
// a second synchronize finds nothing to change
const pending = await db.driver.createSchemaBuilder().log();
assert.deepEqual(pending.upQueries.map((q) => q.query), [], "synchronize again would change nothing");

const authors = db.getRepository("Author");
const posts = db.getRepository("Post");
const joined = new Date("2026-01-02T03:04:05Z");
const ada = await authors.save({ email: "ada@example.com", score: "9.50", joined, meta: { a: [1, 2] } });
assert.equal(ada.id, 1);
await posts.save([{ title: "one", author: ada }, { title: "two", author: ada }]);

const got = await authors.findOne({ where: { id: ada.id }, relations: { posts: true } });
assert.equal(got.email, "ada@example.com");
assert.equal(got.score, "9.50");
assert.equal(got.active, true);
assert.equal(got.joined.toISOString(), joined.toISOString());
assert.deepEqual(got.meta, { a: [1, 2] });
assert.deepEqual(got.posts.map((p) => p.title).sort(), ["one", "two"]);

const n = await db.getRepository("Post").createQueryBuilder("p")
  .innerJoin("p.author", "a").where("a.email = :e", { e: "ada@example.com" }).getCount();
assert.equal(n, 2);

// a transaction that throws takes its writes back; one that returns keeps them
await assert.rejects(db.transaction(async (m) => {
  await m.getRepository("Author").save({ email: "gone@example.com" });
  throw new Error("roll back");
}));
await db.transaction(async (m) => { await m.getRepository("Author").save({ email: "kept@example.com" }); });
assert.deepEqual((await authors.find({ order: { id: "ASC" } })).map((a) => a.email), ["ada@example.com", "kept@example.com"]);

await assert.rejects(authors.save({ email: "ada@example.com" }), (e) => e.driverError?.code === "23505");
assert.equal(await authors.count(), 2);

await db.query("drop table drv_typeorm_post");
await db.query("drop table drv_typeorm_author");
await db.destroy();
console.log("ok");
