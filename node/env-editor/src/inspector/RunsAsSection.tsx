import { Cloud, Container } from "lucide-react";
import type { HostedResource, ModuleDto } from "../types.js";
import { fieldsOf, TextField } from "./HostedSection.js";
import { Segmented } from "./Segmented.js";

/** The `hosted` entry that runs a service module as a Neon Function. */
export const NEON_FUNCTION: HostedResource = {
  vendor: "neon-function",
  connection: { kind: "function" },
};

/** The `hosted` entry that runs a service module as a Databricks App. */
export const DATABRICKS_APP: HostedResource = {
  vendor: "databricks-app",
  connection: { kind: "app" },
};

/** Where a module that can run on a site runs. */
export type RunsAs = "local" | "function" | "app";

/** Whether `hosted` runs its module as a function. */
export function runsAsFunction(hosted: HostedResource | undefined): boolean {
  return hosted?.connection.kind === "function";
}

/** Whether `hosted` runs its module on a site: as a function or an app. */
export function runsOnSite(hosted: HostedResource | undefined): boolean {
  const kind = hosted?.connection.kind;
  return kind === "function" || kind === "app";
}

/** The `hosted` entry for `choice`: none for a local container. */
export function hostedFor(choice: RunsAs): HostedResource | undefined {
  if (choice === "function") return structuredClone(NEON_FUNCTION);
  if (choice === "app") return structuredClone(DATABRICKS_APP);
  return undefined;
}

/**
 * Where a service module that can run on a site runs: in its local container
 * (no `hosted` entry, the default), as a Neon Function on the Neon branch the
 * environment is bound to (`module.function`), or as a Databricks App in its
 * workspace (`module.app`), deployed from the environment's asset bundle. On a
 * site, nothing of the module is rendered locally: no container, no helpers.
 */
export function RunsAsSection({
  module,
  hosted,
  onChange,
}: {
  module: ModuleDto;
  /** The selection's `hosted` entry for the module, if any. */
  hosted: HostedResource | undefined;
  onChange: (hosted: HostedResource | undefined) => void;
}) {
  const fn = runsOnSite(hosted) ? hosted : undefined;
  const choice: RunsAs =
    fn?.connection.kind === "app" ? "app" : fn ? "function" : "local";
  return (
    <section className="border-b border-border px-4 py-3">
      <h3 className="mb-2 text-[10px] font-semibold uppercase tracking-wide text-muted-foreground">
        Where it runs
      </h3>
      <Segmented<RunsAs>
        label="Where it runs"
        value={choice}
        options={[
          {
            value: "local",
            label: "Local container",
            icon: <Container className="h-3.5 w-3.5" />,
          },
          ...(module.function
            ? [
                {
                  value: "function" as const,
                  label: "Neon Function",
                  icon: <Cloud className="h-3.5 w-3.5" />,
                },
              ]
            : []),
          ...(module.app
            ? [
                {
                  value: "app" as const,
                  label: "Databricks App",
                  icon: <Cloud className="h-3.5 w-3.5" />,
                },
              ]
            : []),
        ]}
        onChange={(choice) => onChange(hostedFor(choice))}
      />
      {fn && (
        <div className="mt-3 flex flex-col gap-3">
          {choice === "app" ? (
            <p className="text-xs text-muted-foreground">
              Nothing of it runs locally. The environment's asset bundle deploys
              it to the Databricks workspace as the app{" "}
              <code className="font-mono">{module.app}</code>.
            </p>
          ) : (
            <p className="text-xs text-muted-foreground">
              Nothing of it runs locally. The environment runs on a Neon branch,
              which must already run function{" "}
              <code className="font-mono">{module.function}</code>.
            </p>
          )}
          {fieldsOf(fn.connection).map((f) => (
            <TextField
              key={f.label}
              id={`runs-as.${module.id}.${f.label}`}
              label={f.label}
              value={f.value}
              hint={f.hint}
              onChange={(value) =>
                onChange({ ...fn, connection: f.set(value) })
              }
            />
          ))}
        </div>
      )}
    </section>
  );
}
