import { Test } from "@nestjs/testing";
import { Pool } from "pg";
import { BloodgresServer } from "./connectors/js-frameworks/pg_wire_client.mjs";
import { UsersService } from "./users.service"; // constructor(private readonly pool: Pool)

describe("UsersService (e2e)", () => {
  let bg: BloodgresServer;
  let pool: Pool;

  beforeAll(async () => {
    bg = await BloodgresServer.inMemory("nestjs_test"); // replaces a PostgreSQL container
    pool = new Pool({ connectionString: bg.tcpUrl });
    await pool.query("CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT NOT NULL UNIQUE)");
  });
  afterAll(async () => {
    await pool.end();
    await bg.close();
  });

  it("persists users", async () => {
    const moduleRef = await Test.createTestingModule({
      providers: [UsersService, { provide: Pool, useValue: pool }],
    }).compile();
    // ... exercise moduleRef.get(UsersService) ...
    await moduleRef.close();
  });
});
