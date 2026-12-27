import { Bloodgres } from "@bloodgres/bloodgres";

const db = await Bloodgres.create();
// ... run the schema above with db.exec(...) ...

// Live events inside one WebAssembly instance: one session listens, another enqueues.
const stop = db.onNotification(({ channel, payload }) => {
  console.log(`job ${payload} arrived on ${channel}`);
});
db.exec("LISTEN jobs");

const producer = db.openSession();
producer.exec(`INSERT INTO jobs (kind) VALUES ('send_invoice')`);

db.pollNotifications(); // delivers pending notifications to the listener
stop();
