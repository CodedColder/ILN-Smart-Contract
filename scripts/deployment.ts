import { StrKey } from "@stellar/stellar-sdk";

type NodeSpec = { required: string[]; optional: string[]; standalone?: boolean };

// Contract initialization arguments and optional post-deployment setters.
const manifest: Record<string, NodeSpec> = {
  invoice_liquidity: { required: [], optional: ["iln_distribution", "insurance_pool"] },
  iln_governance: { required: ["invoice_liquidity", "iln_distribution", "reputation_bonus"], optional: [] },
  iln_distribution: { required: ["invoice_liquidity"], optional: [] },
  reputation_bonus: { required: [], optional: [] },
  insurance_pool: { required: [], optional: [], standalone: true },
};

export const artifacts: Record<string, string> = Object.fromEntries(
  Object.keys(manifest).map(name => [name, `target/wasm32v1-none/release/${name}.wasm`])
);
export const contracts = Object.fromEntries(
  Object.entries(artifacts).filter(([name]) => !manifest[name]?.standalone)
);

type Settings = Record<string, string | undefined>;
export function dependencyGraph(config: Settings, versions: Settings = {}) {
  const id = (name: string) => config[name.toUpperCase() + "_ID"];
  const names = Object.keys(manifest);
  const valid = (value?: string) => value && StrKey.isValidContract(value) ? value : null;
  const nodes = Object.entries(manifest).map(([name, spec]) => {
    const address = valid(id(name));
    const unique = address && !names.some(other => other !== name && id(other) === address);
    const edges = [...spec.required, ...spec.optional].map(target => {
      const required = spec.required.includes(target);
      const key = name.toUpperCase() + "_TO_" + target.toUpperCase();
      const configured = valid(config[key]);
      const expected = config["EXPECTED_" + target.toUpperCase() + "_VERSION"];
      const actual = versions[target] ?? config[target.toUpperCase() + "_VERSION"];
      let state = "configured";
      let reason = "";
      if (!config[key] || !id(target)) {
        state = "absent";
        reason = !config[key] ? `missing ${key}` : "missing target ID";
      } else if (!configured || configured !== id(target) ||
                 names.some(other => other !== target && id(other) === configured)) {
        state = "incompatible";
        reason = "invalid, duplicate or miswired target ID";
      } else if (expected && actual !== expected) {
        state = "incompatible";
        reason = actual ? "target version mismatch" : "missing target version";
      }
      return { target, configured, required, state, reason };
    });
    return { name, address, required: !spec.standalone, edges,
      ready: Boolean(unique) && edges.every(edge => !edge.required || edge.state === "configured") };
  });
  return { nodes, ready: nodes.every(node => !node.required || node.ready) };
}

export function printGraph(graph: ReturnType<typeof dependencyGraph>) {
  for (const node of graph.nodes) {
    console.log(`${node.name} (${node.required ? "required" : "optional"}): ${node.address ?? "absent or invalid"}`);
    for (const edge of node.edges) {
      console.log(`  -> ${edge.target} (${edge.required ? "required" : "optional"}) ${edge.configured ?? "-"} ${edge.state} ${edge.reason}`);
    }
  }
  console.log(`Dependency graph: ${graph.ready ? "ready" : "not ready"}`);
}
