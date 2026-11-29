// Sequelize 6 (over node-postgres) against Chronos: `sync` makes the tables, then typed columns, an association,
// a managed transaction, bound parameters in a raw query and a unique violation's code.
import assert from "node:assert/strict";
import { DataTypes, Sequelize, UniqueConstraintError } from "sequelize";

const url = process.env.CHRONOS_URL ?? "postgres://tester@127.0.0.1:5433/main";
const db = new Sequelize(url, { dialect: "postgres", logging: false });
await db.authenticate();

const Author = db.define("Author", {
  email: { type: DataTypes.TEXT, allowNull: false, unique: true },
  score: { type: DataTypes.DECIMAL(10, 2) },
  active: { type: DataTypes.BOOLEAN, defaultValue: true },
  joined: { type: DataTypes.DATE },
  meta: { type: DataTypes.JSONB },
  tags: { type: DataTypes.ARRAY(DataTypes.TEXT) },
}, { tableName: "drv_sequelize_author" });
const Post = db.define("Post", { title: { type: DataTypes.TEXT, allowNull: false } }, { tableName: "drv_sequelize_post" });
Author.hasMany(Post, { foreignKey: "authorId", onDelete: "CASCADE" });
Post.belongsTo(Author, { foreignKey: "authorId" });

await Post.drop();
await Author.drop();
await db.sync();
// `alter` reads the tables back from the catalog and compares
await db.sync({ alter: true });

const joined = new Date("2026-01-02T03:04:05Z");
const ada = await Author.create({ email: "ada@example.com", score: "9.50", joined, meta: { a: [1, 2] }, tags: ["x", "y"] });
assert.equal(ada.id, 1);
await Post.bulkCreate([{ title: "one", authorId: ada.id }, { title: "two", authorId: ada.id }]);

const got = await Author.findByPk(ada.id, { include: Post });
assert.equal(got.email, "ada@example.com");
assert.equal(got.score, "9.50");
assert.equal(got.active, true);
assert.equal(got.joined.toISOString(), joined.toISOString());
assert.deepEqual(got.meta, { a: [1, 2] });
assert.deepEqual(got.tags, ["x", "y"]);
assert.deepEqual(got.Posts.map((p) => p.title).sort(), ["one", "two"]);
assert.ok(got.createdAt instanceof Date);

const [rows] = await db.query("select count(*)::int as n from drv_sequelize_post where \"authorId\" = $1", { bind: [ada.id] });
assert.equal(rows[0].n, 2);

await assert.rejects(db.transaction(async (t) => {
  await Author.create({ email: "gone@example.com" }, { transaction: t });
  throw new Error("roll back");
}));
await db.transaction(async (t) => { await Author.create({ email: "kept@example.com" }, { transaction: t }); });
assert.deepEqual((await Author.findAll({ order: [["id", "ASC"]] })).map((a) => a.email), ["ada@example.com", "kept@example.com"]);

await assert.rejects(Author.create({ email: "ada@example.com" }),
  (e) => e instanceof UniqueConstraintError && e.parent?.code === "23505");
assert.equal(await Author.count(), 2);

await Post.drop();
await Author.drop();
await db.close();
console.log("ok");
