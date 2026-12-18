import { describe, expect, it } from "bun:test";
import type { PlanResult } from "../types";
import { gatewayUrl } from "./useMemberPlans";

/** A plan whose gateway publishes its shared listener on `port`. */
function plan(
  gateway: Partial<PlanResult["gateway"]>,
  port = 9080,
): PlanResult {
  return {
    gateway: {
      listeners: [{ host_port: port }],
      clusters: [],
      admin_port: 9901,
      ...gateway,
    },
  } as unknown as PlanResult;
}

describe("gatewayUrl", () => {
  it("is plain http on localhost without sign-in", () => {
    expect(gatewayUrl(plan({}), "dev")).toBe("http://localhost:9080");
  });

  it("is the secure host the plan carries under sign-in", () => {
    // OpenID Connect sign-in (Authelia or Neon Auth) has no forward-auth block.
    expect(gatewayUrl(plan({ secure_host: "dev-1.localhost" }), "dev")).toBe(
      "https://dev-1.localhost:9080",
    );
  });

  it("falls back to the env name under forward-auth from an older planner", () => {
    const forwardAuth = plan({
      auth: { cluster: "authelia", portal_prefix: "/authelia" },
    });
    expect(gatewayUrl(forwardAuth, "dev")).toBe("https://dev.localhost:9080");
  });

  it("is undefined without a gateway listener", () => {
    expect(gatewayUrl(undefined, "dev")).toBeUndefined();
  });
});
