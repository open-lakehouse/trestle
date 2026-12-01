import type { GraphNodeDto } from "../types.js";
import type { CloudGroupNodeData } from "./nodes/CloudGroupNode.js";

/** The name the group of `cloud` is shown under: the planner's `cloud_name`
 *  ("Neon", "Databricks", "AWS", "Azure", "Hosted"). A snapshot saved before
 *  the planner named clouds has only the raw label; it shows as is, and an
 *  unnamed cloud ("") as "Hosted". */
export function cloudName(cloud: string, name?: string | null): string {
  return name ?? (cloud || "Hosted");
}

/** Whether `node` is one of the environment's modules: not the clients, nor a
 *  service outside the environment that a module calls (a cloud's AI
 *  gateway). Both of those have synthetic ids, which start with `@`. */
export function isModuleNode(node: GraphNodeDto): boolean {
  return !node.id.startsWith("@");
}

/** The key of the site group `node` is drawn in: its `cloud`, or
 *  `<cloud>:<site>` on a named site (the planner's `SiteId::key`). `null` for
 *  what the stack runs. */
export function siteKey(node: GraphNodeDto): string | null {
  if (node.cloud == null) return null;
  return node.site == null ? node.cloud : `${node.cloud}:${node.site}`;
}

/** The frames of a graph's sites, keyed by `siteKey`, in order of their
 *  first member: each site's cloud label, the name its members carry, and its
 *  members (hosted providers and the services outside the environment). */
export function cloudFrames(
  nodes: GraphNodeDto[],
): Map<string, CloudGroupNodeData & { members: GraphNodeDto[] }> {
  const frames = new Map<
    string,
    CloudGroupNodeData & { members: GraphNodeDto[] }
  >();
  for (const n of nodes) {
    const key = siteKey(n);
    if (key == null || n.cloud == null) continue;
    const frame = frames.get(key) ?? { cloud: n.cloud, members: [] };
    frame.name ??= n.cloud_name;
    frame.members.push(n);
    frames.set(key, frame);
  }
  return frames;
}
