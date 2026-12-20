import { expect, open, test } from "nsh/test";

const STEP_TIMEOUT = 120_000;
const GRANT_RETRIES = 5;

test("NDK Camera2 renders live preview into a TextureView, lends YUV_420_888 frames, and releases every handle", async () => {
  const app = await open("./App.tsx");
  for (let attempt = 0; attempt < GRANT_RETRIES; attempt += 1) {
    await app.waitUntil(() => app.shows("text:status:running") || app.shows("text:error:EACCES"), {
      timeout: STEP_TIMEOUT,
    });
    if (app.shows("text:status:running")) break;
    await app.press("id:stop-btn");
    await app.wait(1_000);
    await app.press("id:start-btn");
  }
  await app.waitFor("text:status:running", { timeout: STEP_TIMEOUT });
  await app.waitFor("text:preview:live", { timeout: STEP_TIMEOUT });
  await app.waitFor("text:yuv:valid", { timeout: STEP_TIMEOUT });
  expect(app.shows("text:error:none")).toBe(true);

  await app.press("id:stop-btn");
  await app.waitFor("text:status:released", { timeout: STEP_TIMEOUT });
  await app.waitFor("text:release:clean", { timeout: STEP_TIMEOUT });
}, 12 * STEP_TIMEOUT);
