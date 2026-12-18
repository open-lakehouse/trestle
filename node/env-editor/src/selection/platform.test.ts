import { describe, expect, test } from "bun:test";
import type { CatalogDto, Integration, Selection } from "../types.js";
import {
  defaultProvider,
  featureAvailable,
  featureProvider,
  integrationsOf,
  withFeature,
  withGateway,
  withIntegration,
} from "./platform.js";

const selection = (s: Partial<Selection>): Selection => ({
  modules: [],
  capabilities: [],
  knob_overrides: {},
  ...s,
});

const catalog = {
  modules: [
    { id: "authelia", provider_of: "auth" },
    { id: "jaeger", provider_of: "tracing" },
    { id: "other-tracer", provider_of: "tracing" },
  ],
} as unknown as CatalogDto;

describe("platform features", () => {
  test("policy and identity turn on and off on their own", () => {
    const on = withFeature(selection({}), "policy", true);
    expect(on.platform).toEqual({ policy: true });
    const both = withFeature(on, "identity", true);
    expect(withFeature(both, "identity", undefined).platform).toEqual({
      policy: true,
    });
  });

  test("turning the gateway off drops identity only", () => {
    const s = selection({
      platform: { identity: true, policy: true, observability: true },
    });
    const off = withGateway(s, false);
    expect(off.gateway).toEqual({ enabled: false });
    expect(off.platform).toEqual({ policy: true, observability: true });
    expect(featureAvailable(off, "identity")).toBe(false);
    expect(featureAvailable(off, "policy")).toBe(true);
    expect(featureAvailable(off, "observability")).toBe(true);
    expect(withGateway(off, true).gateway).toBeUndefined();
  });

  test("a default choice resolves to the catalog's first provider", () => {
    expect(
      featureProvider(
        catalog,
        selection({ platform: { observability: true } }),
        "observability",
      ),
    ).toBe("jaeger");
    expect(
      featureProvider(
        catalog,
        selection({ platform: { observability: "other-tracer" } }),
        "observability",
      ),
    ).toBe("other-tracer");
    expect(featureProvider(catalog, selection({}), "identity")).toBeUndefined();
  });

  test("identity on by default is neon-auth on Neon, the first provider elsewhere", () => {
    const withNeonAuth = {
      modules: [
        ...catalog.modules,
        { id: "neon-auth", provider_of: "auth" },
        {
          id: "neon-storage",
          provider_of: "object_store",
          hosted: { kind: "s3", default: { vendor: "neon" } },
        },
      ],
    } as unknown as CatalogDto;
    const identity = { platform: { identity: true } } as const;
    expect(featureProvider(withNeonAuth, selection(identity), "identity")).toBe(
      "authelia",
    );
    expect(
      defaultProvider(
        withNeonAuth,
        selection({
          ...identity,
          modules: ["unity-catalog-rs"],
          hosted: {
            "unity-catalog-rs": {
              vendor: "neon-function",
              connection: { kind: "function" },
            },
          },
        } as Partial<Selection>),
        "identity",
      ),
    ).toBe("neon-auth");
    // A Neon bucket alone makes it a Neon environment too.
    expect(
      featureProvider(
        withNeonAuth,
        selection({ ...identity, modules: ["neon-storage"] }),
        "identity",
      ),
    ).toBe("neon-auth");
    // Without `neon-auth` in the catalog, the first provider still.
    expect(
      defaultProvider(
        catalog,
        selection({ modules: ["neon-storage"] }),
        "identity",
      ),
    ).toBe("authelia");
  });

  test("only integration opt-outs are stored", () => {
    const out = withIntegration(selection({}), "opa", "observability", false);
    expect(out.integrations).toEqual({ opa: { observability: false } });
    expect(
      withIntegration(out, "opa", "observability", true).integrations,
    ).toEqual({});
  });

  test("a module's integrations are listed in feature order", () => {
    const integrations: Integration[] = [
      {
        module: "envoy",
        feature: "observability",
        provider: "jaeger",
        state: "disabled",
      },
      {
        module: "envoy",
        feature: "identity",
        provider: "authelia",
        state: "active",
        protocol: "forward-auth",
      },
      {
        module: "opa",
        feature: "observability",
        provider: "jaeger",
        state: "disabled",
      },
    ];
    expect(integrationsOf(integrations, "envoy").map((i) => i.feature)).toEqual(
      ["identity", "observability"],
    );
  });
});
