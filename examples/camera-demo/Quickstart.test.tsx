import { expect, open, test } from "nsh/test";

const FAKE = "nsh-camera-kit/camera";

test("Quickstart checks availability, requests authorization on user press, starts preview, and closes on cleanup", async () => {
  const app = await open("./Quickstart.tsx");
  await app.waitFor("text:available=true|auth=notDetermined|state=idle");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(0);

  await app.press("id:grant-btn");
  await app.waitFor("text:available=true|auth=granted|state=running");
  expect(await app.fake(FAKE, "authorizationRequestCount")).toBe(1);
  expect(await app.fake(FAKE, "activeCaptures")).toHaveLength(1);
  expect(await app.fake(FAKE, "attachedPreviews")).toHaveLength(1);

  await app.press("id:stop-btn");
  await app.waitFor("text:available=true|auth=granted|state=idle");
  expect(await app.fake(FAKE, "activeCaptures")).toEqual([]);
});
