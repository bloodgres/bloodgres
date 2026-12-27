import { Test } from "@nestjs/testing";
import { TypeOrmModule } from "@nestjs/typeorm";
import { BloodgresServer } from "./connectors/js-frameworks/pg_wire_client.mjs";
import { UserEntity } from "./user.entity";

describe("UsersService (e2e)", () => {
  let bg: BloodgresServer;

  beforeAll(async () => {
    bg = await BloodgresServer.inMemory("nestjs_test"); // replaces a PostgreSQL container
  });
  afterAll(() => bg.close());

  it("persists entities through TypeORM", async () => {
    const moduleRef = await Test.createTestingModule({
      imports: [
        TypeOrmModule.forRoot({ type: "postgres", url: bg.tcpUrl, entities: [UserEntity] }),
        TypeOrmModule.forFeature([UserEntity]),
      ],
    }).compile();
    // ... exercise your services ...
    await moduleRef.close();
  });
});
