-- Frozen Phase 0 SQL Corpus captured live from unmodified Laravel for Rust v0.5.0 (database-postgres + ai)
-- Executed and verified 43/43 passing against Bloodgres (Blood 0.0.23, PG v3.0 binary wire over Unix socket).

-- 01-12: AI SDK + pgvector migrations (laravel::ai::tables!() + ensure_vector_extension + HNSW)
BEGIN;
create extension if not exists vector;
create table "agent_conversations" ("id" varchar(36) not null, "participant_type" varchar(255) not null, "participant_id" varchar(255) not null, "title" varchar(255) not null, "meta" text null, "created_at" timestamp(6) without time zone not null, "updated_at" timestamp(6) without time zone not null, primary key ("id"));
create index "agent_conversations_participant_type_participant_id_updated_at_index" on "agent_conversations" ("participant_type", "participant_id", "updated_at");
create index "agent_conversations_updated_at_index" on "agent_conversations" ("updated_at");
create table "agent_conversation_messages" ("id" bigserial not null primary key, "conversation_id" varchar(36) not null, "agent" varchar(255) not null, "role" varchar(32) not null, "status" varchar(32) not null, "content" text not null, "payload" text not null, "usage" text null, "meta" text null, "created_at" timestamp(6) without time zone not null);
create index "agent_conversation_messages_conversation_id_id_index" on "agent_conversation_messages" ("conversation_id", "id");
create index "agent_conversation_messages_conversation_id_status_created_at_index" on "agent_conversation_messages" ("conversation_id", "status", "created_at");
create table "conversation_users" ("id" bigserial not null primary key, "name" varchar(255) not null);
create table "knowledge_docs" ("id" bigserial not null primary key, "title" varchar(255) not null, "content" text not null, "published" boolean not null default FALSE, "embedding" vector(4) not null);
create index "knowledge_docs_embedding_vectorindex" on "knowledge_docs" using hnsw ("embedding" vector_cosine_ops);
COMMIT;

-- 13-24: Model creation + AI Agent Turn 1 + #[ai::tool] DB lookup + per-step message persistence
insert into "conversation_users" ("name") values ($1) returning "id", "name";
insert into "agent_conversations" ("id", "participant_type", "participant_id", "title", "meta", "created_at", "updated_at") values ($1, $2, $3, $4, $5, $6, $7);
insert into "agent_conversation_messages" ("conversation_id", "agent", "role", "status", "content", "payload", "usage", "meta", "created_at") values ($1, $2, $3, $4, $5, $6, $7, $8, $9);
update "agent_conversations" set "updated_at" = $1 where "id" = $2;
select "conversation_users"."id", "conversation_users"."name" from "conversation_users" where "conversation_users"."id" = $1 limit 1;

-- 25-32: AI Agent Turn 2 resume + participant ownership enforcement
select "id", "participant_type", "participant_id" from "agent_conversations" where "id" = $1 limit 1;
select "payload" from "agent_conversation_messages" where "conversation_id" = $1 order by "id" desc limit 100;

-- 33-38: Conversation pruning + aggregate verification
select "id" from "agent_conversations" where "updated_at" < $1;
delete from "agent_conversation_messages" where "conversation_id" in ($1);
delete from "agent_conversations" where "id" in ($1);
select count(*) as "aggregate" from "agent_conversation_messages" where "conversation_id" = $1;

-- 39-43: pgvector embeddings insert, similar_to, cosine_distance projection, and tools::similarity_search RAG
insert into "knowledge_docs" ("title", "content", "published", "embedding") values ($1, $2, $3, $4::vector);
select "knowledge_docs"."id", "knowledge_docs"."title", "knowledge_docs"."content", "knowledge_docs"."published", "knowledge_docs"."embedding" from "knowledge_docs" where ("knowledge_docs"."embedding" <=> $1::vector) <= $2 order by ("knowledge_docs"."embedding" <=> $3::vector) asc nulls last limit 5;
select "title", ("knowledge_docs"."embedding" <=> $1::vector) as "distance" from "knowledge_docs" where ("knowledge_docs"."embedding" <=> $2::vector) <= $3 order by ("knowledge_docs"."embedding" <=> $4::vector) asc nulls last;
select "knowledge_docs"."id", "knowledge_docs"."title", "knowledge_docs"."content", "knowledge_docs"."published", "knowledge_docs"."embedding" from "knowledge_docs" where ("knowledge_docs"."embedding" <=> $1::vector) <= $2 order by ("knowledge_docs"."embedding" <=> $3::vector) asc nulls last limit 10;
