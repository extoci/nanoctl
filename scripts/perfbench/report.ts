import type { ClaimResult, StageComparison } from "./compare";

export function escapeHtml(value: unknown): string {
  return String(value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function number(value: number | null | undefined, digits = 3): string {
  return value === null || value === undefined || !Number.isFinite(value)
    ? "n/a"
    : value.toFixed(digits);
}

function spreadCell(value: {
  median: number | null;
  min: number | null;
  max: number | null;
  ci95Median?: [number, number] | null;
}): string {
  if (value.median === null) return "n/a";
  const range =
    value.min !== null && value.max !== null
      ? ` <small>[${number(value.min)}–${number(value.max)}]</small>`
      : "";
  const ci = value.ci95Median
    ? ` <small>CI ${number(value.ci95Median[0])}–${number(value.ci95Median[1])}</small>`
    : "";
  return `${number(value.median)}${range}${ci}`;
}

function badge(status: string): string {
  const klass = status.replaceAll(" ", "-").toLowerCase();
  return `<span class="badge ${escapeHtml(klass)}">${escapeHtml(status)}</span>`;
}

export function renderHtmlReport(options: {
  title: string;
  generatedAt: string;
  baselineRevision: string;
  candidateRevision: string;
  repeats: number;
  order: string[];
  suites: string[];
  workloads: string[];
  comparisons: StageComparison[];
  claims: ClaimResult[];
  evidenceFiles: { label: string; repetition: number; path: string; sha: string; suite: string }[];
  rawFiles: { path: string; label: string }[];
  environmentHtml: string;
  clockHtml: string;
  instrumentationHtml: string;
}): string {
  const rows = options.comparisons
    .map((comparison) => {
      const deltaClass =
        comparison.deltaP95 === null
          ? ""
          : comparison.deltaP95 < 0
            ? "better"
            : comparison.deltaP95 > 0
              ? "worse"
              : "";
      return `<tr>
        <td><strong>${escapeHtml(comparison.stage)}</strong><br><small>${escapeHtml(comparison.key)}</small></td>
        <td>${escapeHtml(comparison.workload)}<br><small>${escapeHtml(comparison.pathType)} · ${escapeHtml(comparison.evidenceClass)}</small></td>
        <td>${spreadCell(comparison.baseline.p50)}</td>
        <td>${spreadCell(comparison.baseline.p95)}</td>
        <td>${spreadCell(comparison.candidate.p50)}</td>
        <td>${spreadCell(comparison.candidate.p95)}</td>
        <td class="${deltaClass}">${number(comparison.deltaP50)}</td>
        <td class="${deltaClass}">${number(comparison.deltaP95)}</td>
        <td>${comparison.meanDifferenceCi95 ? `${number(comparison.meanDifferenceCi95[0])}–${number(comparison.meanDifferenceCi95[1])}` : "n/a"}</td>
        <td>${badge(comparison.status)}</td>
      </tr>`;
    })
    .join("\n");
  const claimRows = options.claims
    .map(
      (result) => `<tr>
        <td>${badge(result.status)}</td>
        <td><strong>${escapeHtml(result.id)}</strong><br>${escapeHtml(result.claim.claim)}</td>
        <td>${escapeHtml(result.claim.metric)}<br><small>${escapeHtml(result.claim.measurementBoundary)}</small></td>
        <td>${escapeHtml(result.claim.workload)}</td>
        <td>${escapeHtml(result.claim.baseline)}</td>
        <td><code>${escapeHtml(JSON.stringify(result.claim.acceptanceRule))}</code></td>
        <td>${escapeHtml(result.reason)}<br><small>Recorded evidence: ${escapeHtml(result.claim.evidence)}</small></td>
      </tr>`,
    )
    .join("\n");
  const evidenceLinks = options.evidenceFiles
    .map(
      (file) =>
        `<li><a href="${escapeHtml(file.path)}">${escapeHtml(file.label)} repetition ${file.repetition} ${escapeHtml(file.suite)}</a> <code>${escapeHtml(file.sha.slice(0, 12))}</code></li>`,
    )
    .join("\n");
  const rawLinks = options.rawFiles
    .map((file) => `<li><a href="${escapeHtml(file.path)}">${escapeHtml(file.label)}</a></li>`)
    .join("\n");
  const data = JSON.stringify({
    comparisons: options.comparisons,
    claims: options.claims.map((result) => ({ ...result, claim: result.claim.id })),
  }).replaceAll("</", "<\\/");
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${escapeHtml(options.title)}</title>
<style>
:root{color-scheme:dark;font-family:Inter,ui-sans-serif,system-ui,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;background:#08090b;color:#e8eaed}
body{margin:0;padding:32px;max-width:1500px;margin-inline:auto}
h1{font-size:30px;margin:0 0 8px}h2{margin-top:34px;font-size:20px}h3{font-size:16px;margin-bottom:8px}
a{color:#8ab4ff}code,small{color:#9aa0a6}table{width:100%;border-collapse:collapse;font-size:13px;background:#101216;border:1px solid #292d33;border-radius:12px;overflow:hidden}
th,td{padding:10px 12px;border-bottom:1px solid #292d33;vertical-align:text-top;text-align:left}th{background:#181b20;color:#c6cacf;font-weight:650;position:sticky;top:0}tr:last-child td{border-bottom:0}
.badge{display:inline-block;border-radius:999px;padding:3px 8px;font-size:11px;font-weight:700;text-transform:uppercase;letter-spacing:.04em;background:#333;border:1px solid #555}.verified{background:#123f2a;color:#8ff0b3;border-color:#227344}.failed,.failed-or-unsupported{background:#4a1f24;color:#ff9ba3;border-color:#823642}.unverified,.missing-baseline,.missing-candidate{background:#4a3b18;color:#ffd98a;border-color:#856b2c}.compared{background:#173c5d;color:#a8d5ff;border-color:#2a6596}
.better{color:#8ff0b3}.worse{color:#ff9ba3}.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(280px,1fr));gap:14px}.card{background:#101216;border:1px solid #292d33;border-radius:14px;padding:16px}.warning{border-color:#856b2c;background:#221b0d}.nowrap{white-space:nowrap}
</style>
</head>
<body>
<header>
<h1>${escapeHtml(options.title)}</h1>
<p>Generated ${escapeHtml(options.generatedAt)} · baseline <code>${escapeHtml(options.baselineRevision)}</code> → candidate <code>${escapeHtml(options.candidateRevision)}</code> · ${options.repeats} alternating repetition(s): ${escapeHtml(options.order.join(", "))}</p>
<p>Suites: ${escapeHtml(options.suites.join(", "))} · Workloads: ${escapeHtml(options.workloads.join(", "))}</p>
</header>
<section class="grid">
<div class="card"><h3>Environment</h3>${options.environmentHtml}</div>
<div class="card"><h3>Clock domains</h3>${options.clockHtml}</div>
<div class="card"><h3>Instrumentation</h3>${options.instrumentationHtml}</div>
</section>
<section class="card warning">
<strong>Evidence boundary:</strong> simulated and reference-component results measure the harness/model only. They cannot verify hardware encoder, OS input injection, physical display, iPhone, Windows GPU, or complete production-path claims. Missing samples, timeouts, drops, and unsupported hardware are explicit failures/unverified evidence, never successful zero-latency results.
</section>
<h2>Stage comparison</h2>
<table><thead><tr><th>Stage</th><th>Workload / class</th><th>Baseline p50 ms</th><th>Baseline p95 ms</th><th>Candidate p50 ms</th><th>Candidate p95 ms</th><th>Δ p50 ms</th><th>Δ p95 ms</th><th>Mean Δ CI95</th><th>Status</th></tr></thead><tbody>${rows}</tbody></table>
<h2>Measurement boundaries</h2>
<table><thead><tr><th>Stage</th><th>Workload</th><th>Boundary</th><th>Drops/failures (baseline → candidate)</th></tr></thead><tbody>${options.comparisons
    .map(
      (comparison) =>
        `<tr><td>${escapeHtml(comparison.stage)}</td><td>${escapeHtml(comparison.workload)}</td><td>${escapeHtml(comparison.measurementBoundary)}</td><td>${comparison.baseline.drops}/${comparison.baseline.failures} → ${comparison.candidate.drops}/${comparison.candidate.failures}</td></tr>`,
    )
    .join("\n")}</tbody></table>
<h2>Performance claim inventory</h2>
<table><thead><tr><th>Status</th><th>Claim</th><th>Metric / boundary</th><th>Workload</th><th>Baseline</th><th>Acceptance rule</th><th>Evaluation / recorded evidence</th></tr></thead><tbody>${claimRows}</tbody></table>
<h2>Raw machine-readable evidence</h2>
<ul>${evidenceLinks}</ul>
<h2>Raw command output</h2>
<ul>${rawLinks || "<li>No external command output captured.</li>"}</ul>
<script type="application/json" id="comparison-data">${data}</script>
</body></html>\n`;
}
