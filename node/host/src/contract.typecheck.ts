// Compile-time proof (typechecked by `tsc --noEmit`, never built or shipped)
// that `PLACEMENTS` lists every `Placement` and nothing else, for
// `contract.test.ts` to compare with the Rust side's values.
import type { Placement } from "./types.js";

const placements: Record<Placement, true> = { local: true, remote: true };

/** Every `Placement`, as the TypeScript side has them. */
export const PLACEMENTS = Object.keys(placements) as Placement[];
