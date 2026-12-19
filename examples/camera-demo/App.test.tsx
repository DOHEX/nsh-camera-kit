import { expect, open, test } from "nsh/test";

test("Camera.available resolves false on headless default and exposes stable error codes", async () => {
  const app = await open("./App.tsx");
  await app.waitFor("text:camera:unavailable");
  expect(app.shows("text:code:ERR_FEATURE_UNAVAILABLE_ON_PLATFORM")).toBe(true);
  expect(
    app.shows(
      "text:EACCES,EBUSY,EIO,ENOENT,ERR_FEATURE_UNAVAILABLE_ON_PLATFORM,ERR_PERMISSION_UNDECLARED,ERR_UNSUPPORTED",
    ),
  ).toBe(true);
});

test("Camera.available resolves false on web and desktop platforms", async () => {
  for (const platform of ["web", "macos", "windows", "linux"] as const) {
    const app = await open("./App.tsx", { platform });
    await app.waitFor("text:camera:unavailable");
  }
});
