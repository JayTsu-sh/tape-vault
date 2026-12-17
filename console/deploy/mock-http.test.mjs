import test from "node:test";
import { fileURLToPath } from "node:url";
import { spawn } from "node:child_process";
import assert from "node:assert/strict";
import { once } from "node:events";
import { randomUUID } from "node:crypto";
test(
  "逻辑库操作原样重放，归位后继续原共享 I/E 等待任务",
  { timeout: 18000 },
  async () => {
    const script = fileURLToPath(new URL("./mock-ltfsd.mjs", import.meta.url));
    const child = spawn(process.execPath, [script], {
      env: {
        ...process.env,
        MOCK_UI_ROOT: fileURLToPath(new URL("../dist", import.meta.url)),
        MOCK_LTFSD_HOST: "127.0.0.1",
        MOCK_LTFSD_PORT: "0",
      },
      stdio: ["ignore", "pipe", "inherit"],
    });
    try {
      const [data] = await once(child.stdout, "data");
      const url =
        data.toString().match(/http:\/\/127\.0\.0\.1:\d+/)[0] +
        "/api/libraries/LIB-A/admin";
      const ns = "11111111-1111-4111-8111-111111111111";
      const call = async (path, method = "GET", body) => {
        const r = await fetch(url + path, {
          method,
          headers: {
            "x-tapers-catalog-namespace": ns,
            "content-type": "application/json",
          },
          body: JSON.stringify(body),
        });
        return [r.status, await r.json()];
      };
      const created = {
        version: 1,
        id: randomUUID(),
        name: "试验逻辑库",
        resources: { drives: ["D3"], storage_slots: [10], ie_slots: [] },
      };
      const first = await call("/logical-libraries", "POST", created);
      assert.equal(first[0], 200, JSON.stringify(first));
      const path = "/logical-libraries/" + created.id;
      assert.equal((await call(path))[1].logical_library.id, created.id);
      assert.deepEqual(
        await call("/logical-libraries", "POST", created),
        first,
      );
      assert.equal(
        (
          await call("/logical-libraries", "POST", { ...created, name: "改名" })
        )[0],
        409,
      );
      const patch = {
        operation: randomUUID(),
        version: 1,
        revision: 1,
        replacement: { name: "改名", resources: created.resources },
      };
      const edited = await call(path, "PATCH", patch);
      assert.equal(edited[1].deleted, false);
      assert.deepEqual(await call(path, "PATCH", patch), edited);
      const remove = {
        operation: randomUUID(),
        version: 1,
        revision: 2,
        replacement: null,
      };
      const deleted = await call(path, "DELETE", remove);
      assert.equal(deleted[1].deleted, true);
      assert.deepEqual(await call(path, "DELETE", remove), deleted);
      const move = async (barcode, destination) => {
        const tape = (await call("/tapes/" + barcode))[1].tape;
        const assignment = tape.assignment;
        const pool = tape.pool_id ?? null;
        const change = {
          kind: "media-move",
          barcode,
          destination,
          source: tape.address,
          pool,
          volume: assignment?.volume ?? null,
          revision: assignment?.revision ?? null,
          logical_library: tape.logical_library_id,
        };
        return call(
          (pool ? "/pools/" + pool : "") + "/tapes/" + barcode + "/move",
          "POST",
          {
            version: 1,
            library: "LIB-A",
            namespace: ns,
            epoch: 3,
            operation: randomUUID(),
            change,
          },
        );
      };
      const queued = await move("A00015L8", "ieslot");
      assert.equal(queued[1].waiting_shared_ie, true, JSON.stringify(queued));
      assert.deepEqual(
        (await call(path + "/changes/" + remove.operation))[1],
        deleted[1],
      );
      assert.equal(deleted[1].logical_library.name, "改名");
      const waitTask = async (id) => {
        const deadline = Date.now() + 5500;
        let result;
        do {
          result = (await call("/tasks/3/" + id))[1];
          if (["succeeded", "failed", "cancelled"].includes(result.status))
            return result;
          await new Promise((resolve) => setTimeout(resolve, 80));
        } while (Date.now() < deadline);
        assert.fail(JSON.stringify(result));
      };
      const returned = await move("AA001L8", "homeslot");
      assert.equal(returned[0], 202, JSON.stringify(returned));
      assert.equal((await waitTask(returned[1].operation)).status, "succeeded");
      const firstWaiting = (
        await call("/tasks/3/cccccccc-cccc-4ccc-8ccc-000000000001")
      )[1];
      assert.equal(
        firstWaiting.status,
        "succeeded",
        JSON.stringify(firstWaiting),
      );
      assert.equal(
        (await call("/tasks/3/" + queued[1].operation))[1].waiting_shared_ie,
        true,
      );
      const secondReturn = await move("AA002L8", "homeslot");
      assert.equal(secondReturn[0], 202, JSON.stringify(secondReturn));
      const status = await waitTask(queued[1].operation);
      assert.equal(status.status, "succeeded", JSON.stringify(status));
      assert.equal(status.waiting_shared_ie, false);
      const base = new URL(url).origin;
      const getResources = async () =>
        (await fetch(base + "/api/mock/resources")).json();
      const original = await getResources();
      const aa005 = (await call("/tapes/AA005L8"))[1].tape;
      const unassign = await call(
        "/pools/" + aa005.pool_id + "/tapes/AA005L8/unassign",
        "POST",
        {
          version: 1,
          library: "LIB-A",
          namespace: ns,
          epoch: 3,
          operation: randomUUID(),
          change: {
            kind: "media-unassign",
            barcode: aa005.barcode,
            pool: aa005.pool_id,
          },
        },
      );
      assert.equal((await waitTask(unassign[1].operation)).status, "succeeded");
      const current = await getResources();
      assert.notEqual(current.revision, original.revision);
      assert.ok(
        current.resources.groups.every(
          (group) =>
            !group.tapes.some((tape) => tape.barcode === aa005.barcode),
        ),
      );
      current.resources.pools.push({
        name: "独立新池",
        groups: ["增量备份 B"],
      });
      const saved = await fetch(base + "/api/mock/resources", {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(current),
      });
      assert.equal(saved.status, 200, await saved.text());
    } finally {
      child.kill();
    }
  },
);
