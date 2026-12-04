// What `neon deploy` applies to a branch; `trestle deploy <branch>` runs it
// after the release's migrate steps, and configures Neon Auth after it.
//
// The release's functions, triggers and branch policy come from
// `.trestle/release.ts`, which `trestle deploy` writes from the release
// deploy.toml pins (don't edit it; it is regenerated). Add your own functions
// or settings here. The branch being deployed is TRESTLE_NEON_BRANCH.
//
// Function `env` is for non-secret settings only. Set secrets once per branch
// on Neon (`trestle secrets check <branch>` lists the missing ones); `neon
// deploy` leaves env it doesn't declare alone.

import { defineConfig } from "@neon/config/v1";
import release from "./.trestle/release.ts";

export default defineConfig({
  // Neon Auth on every branch; `trestle deploy` sets the rest.
  auth: true,
  ...release,
});
