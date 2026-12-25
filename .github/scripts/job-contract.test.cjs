const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { mkdtempSync, readFileSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const { test } = require("node:test");

const ROOT = join(__dirname, "..", "..");
const OPENAPI_PATH = join(ROOT, "workers", "api", "openapi.json");
const CONTRACT_PATH = join(ROOT, "workers", "api", "job-contract.ts");
const OPENAPI_SPEC = JSON.parse(readFileSync(OPENAPI_PATH, "utf8"));
const CONTRACT_SOURCE = readFileSync(CONTRACT_PATH, "utf8");

const ROUTES = ["/v1/jobs", "/v1/jobs/{id}/retry"];
const STRICT_REFUSAL_STATUSES = [422, 429];
const UNNARROWED_ERROR_STATUSES = { "/v1/jobs": ["400"] };
const TSC_COMMAND = process.platform === "win32" ? "tsc.cmd" : "tsc";

function literalUnion(values, quote = '"') {
  if (values.length === 0) return "never";
  return values
    .map((value) => (quote === '"' ? JSON.stringify(value) : `'${value}'`))
    .join(" | ");
}

function codesByStatus(spec) {
  const byStatus = new Map();
  for (const [code, entry] of Object.entries(spec["x-error-codes"])) {
    for (const status of entry.statuses) {
      const key = String(status);
      if (!byStatus.has(key)) byStatus.set(key, []);
      byStatus.get(key).push(code);
    }
  }
  for (const codes of byStatus.values()) codes.sort();
  return byStatus;
}

function generateCheckTs(spec) {
  const catalog = codesByStatus(spec);
  const publishedEntries = [...catalog.entries()]
    .sort(([a], [b]) => Number(a) - Number(b))
    .map(([status, codes]) => `  ${JSON.stringify(status)}: ${literalUnion(codes)};`)
    .join("\n");

  const routeAssertions = ROUTES.map((route, index) => {
    const responses = spec.paths?.[route]?.post?.responses;
    if (!responses || typeof responses !== "object") {
      throw new Error(`openapi.json is missing POST ${route} responses`);
    }
    const publishedStatuses = Object.keys(responses).sort((a, b) => Number(a) - Number(b));
    const allowUnbounded = literalUnion(UNNARROWED_ERROR_STATUSES[route] ?? []);

    const refusalChecks = STRICT_REFUSAL_STATUSES.filter((status) =>
      Object.prototype.hasOwnProperty.call(responses, String(status)),
    ).map((status) => {
      const expected = catalog.get(String(status)) ?? [];
      return `type _Route${index}Exact${status} = AssertTrue<AssertExactRefusalCodes<${JSON.stringify(route)}, ${status}, Route${index}Responses, ${literalUnion(expected)}>>;`;
    });

    return [
      `type Route${index}Op = RequiredProp<JobWriteOperations, ${JSON.stringify(route)}>;`,
      `type Route${index}Responses = RequiredProp<Route${index}Op, "responses">;`,
      `type _Route${index}Published = AssertTrue<AssertPublishedStatuses<${JSON.stringify(route)}, Route${index}Responses, ${literalUnion(publishedStatuses)}>>;`,
      `type _Route${index}Listed = AssertTrue<AssertValidListedErrors<${JSON.stringify(route)}, Route${index}Responses, ${allowUnbounded}>>;`,
      ...refusalChecks,
    ].join("\n");
  });

  return `import type { JobWriteOperations } from "./job-contract";

type AssertTrue<T extends true> = T;
type IsAny<T> = 0 extends 1 & T ? true : false;
type IsNever<T> = [T] extends [never] ? true : false;
type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends (<T>() => T extends B ? 1 : 2)
    ? true
    : false;
type ExactEqual<A, B> =
  IsAny<A> extends true ? false :
  IsAny<B> extends true ? false :
  Equal<A, B>;
type NonNever<T> =
  IsAny<T> extends true ? { readonly error: "check evaluated to any" } :
  IsNever<T> extends true ? { readonly error: "check evaluated to never" } :
  T;
type AllKeys<T> =
  IsAny<T> extends true ? never :
  IsNever<T> extends true ? never :
  T extends unknown ? keyof T : never;
type RequiredProp<T, K extends PropertyKey> =
  IsAny<T> extends true ? never :
  IsNever<T> extends true ? never :
  K extends keyof T
    ? {} extends Pick<T, K>
      ? never
      : T[K]
    : never;
type RequiredStatus<R, N extends number> =
  IsAny<R> extends true ? never :
  IsNever<R> extends true ? never :
  N extends keyof R
    ? {} extends Pick<R, N> ? never : R[N]
    : \`\${N}\` extends keyof R
      ? {} extends Pick<R, \`\${N}\`> ? never : R[\`\${N}\`]
      : never;
type ErrorCodeOf<Response> = RequiredProp<RequiredProp<Response, "error">, "code">;

type PublishedErrorCodes = {
${publishedEntries}
};

type AssertPublishedStatuses<Route extends string, R, Allowed extends string> = NonNever<
  IsAny<R> extends true
    ? { readonly error: "responses must not be any"; readonly route: Route }
    : IsNever<R> extends true
      ? { readonly error: "responses missing or never"; readonly route: Route }
      : Exclude<AllKeys<R>, string | number> extends never
        ? IsNever<AllKeys<R>> extends true
          ? { readonly error: "responses has no status keys"; readonly route: Route }
          : [\`\${AllKeys<R> & (string | number)}\`] extends [Allowed]
            ? true
            : {
                readonly error: "job-contract.ts lists status not published by openapi.json";
                readonly route: Route;
                readonly undocumented: Exclude<\`\${AllKeys<R> & (string | number)}\`, Allowed>;
                readonly allowed: Allowed;
              }
        : { readonly error: "responses has non-status key"; readonly route: Route }
>;

type AssertExactRefusalCodes<Route extends string, Status extends number, R, Expected> = NonNever<
  IsAny<R> extends true
    ? { readonly error: "responses must not be any"; readonly route: Route; readonly status: Status }
    : IsNever<R> extends true
      ? { readonly error: "responses missing or never"; readonly route: Route; readonly status: Status }
      : R extends unknown
        ? ExactEqual<ErrorCodeOf<RequiredStatus<R, Status>>, Expected> extends true
          ? true
          : {
              readonly error: "job-contract.ts refusal codes differ from openapi.json x-error-codes";
              readonly route: Route;
              readonly status: Status;
              readonly missing: Exclude<Expected, ErrorCodeOf<RequiredStatus<R, Status>>>;
              readonly extra: Exclude<ErrorCodeOf<RequiredStatus<R, Status>>, Expected>;
              readonly actual: ErrorCodeOf<RequiredStatus<R, Status>>;
              readonly expected: Expected;
            }
        : never
>;

type AssertPublishedErrorCode<Route extends string, Status extends PropertyKey, Code, Allowed> =
  [Code] extends [Allowed]
    ? true
    : {
        readonly error: "error.code not published for this status in openapi.json";
        readonly route: Route;
        readonly status: Status;
        readonly actual: Code;
        readonly allowed: Allowed;
      };

type CheckListedStatus<Route extends string, R, K extends keyof R, AllowUnbounded extends string> =
  \`\${K & (string | number)}\` extends keyof PublishedErrorCodes
    ? {} extends Pick<R, K>
      ? { readonly error: "error status must not be optional"; readonly route: Route; readonly status: K }
      : IsAny<R[K]> extends true
        ? { readonly error: "error response must not be any"; readonly route: Route; readonly status: K }
        : IsNever<R[K]> extends true
          ? { readonly error: "error response must not be never"; readonly route: Route; readonly status: K }
          : IsAny<ErrorCodeOf<R[K]>> extends true
            ? { readonly error: "error.code must not be any"; readonly route: Route; readonly status: K }
            : IsNever<ErrorCodeOf<R[K]>> extends true
              ? { readonly error: "error.code missing, optional, or never"; readonly route: Route; readonly status: K }
              : \`\${K & (string | number)}\` extends AllowUnbounded
                ? ExactEqual<ErrorCodeOf<R[K]>, string> extends true
                  ? true
                  : AssertPublishedErrorCode<Route, K, ErrorCodeOf<R[K]>, PublishedErrorCodes[\`\${K & (string | number)}\`]>
                : AssertPublishedErrorCode<Route, K, ErrorCodeOf<R[K]>, PublishedErrorCodes[\`\${K & (string | number)}\`]>
    : true;

type AssertValidListedErrors<Route extends string, R, AllowUnbounded extends string> = NonNever<
  IsAny<R> extends true
    ? { readonly error: "responses must not be any"; readonly route: Route }
    : IsNever<R> extends true
      ? { readonly error: "responses missing or never"; readonly route: Route }
      : R extends unknown
        ? { [K in keyof R]-?: CheckListedStatus<Route, R, K, AllowUnbounded> }[keyof R]
        : never
>;

${routeAssertions.join("\n\n")}
`;
}

function verifyJobContract(spec, contractSource) {
  const dir = mkdtempSync(join(tmpdir(), "sonari-job-contract-"));
  try {
    writeFileSync(join(dir, "job-contract.ts"), contractSource);
    writeFileSync(join(dir, "check.ts"), generateCheckTs(spec));
    writeFileSync(
      join(dir, "tsconfig.json"),
      JSON.stringify({
        compilerOptions: {
          noEmit: true,
          strict: true,
          exactOptionalPropertyTypes: true,
          module: "esnext",
          moduleResolution: "bundler",
          skipLibCheck: true,
          types: [],
        },
        files: ["check.ts"],
      }),
    );
    const run = spawnSync(TSC_COMMAND, ["-p", join(dir, "tsconfig.json")], {
      encoding: "utf8",
    });
    if (run.error) {
      throw new Error(
        `failed to run ${TSC_COMMAND} to check workers/api/job-contract.ts: ${run.error.message}`,
      );
    }
    if (run.signal) {
      throw new Error(`${TSC_COMMAND} terminated by signal ${run.signal}`);
    }
    return {
      ok: run.status === 0,
      output: `${run.stdout ?? ""}${run.stderr ?? ""}`.trim(),
    };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function fixtureContract(spec, overrides = {}) {
  const catalog = codesByStatus(spec);
  const create422 = literalUnion(catalog.get("422"), "'");
  const rateLimit = literalUnion(catalog.get("429"), "'");
  const errorType =
    overrides.errorType ??
    "export type JobApiError<Code extends string = string> = { error: { code: Code; message: string; retryable: boolean; request_id: string } }";
  const prefix = overrides.prefix ?? "";
  const createLines = [
    "      202: unknown",
    "      400: JobApiError",
    overrides.create422 !== null ? `      ${overrides.create422 ?? `422: JobApiError<${create422}>`}` : null,
    overrides.create429 !== null ? `      ${overrides.create429 ?? `429: JobApiError<${rateLimit}>`}` : null,
  ].filter(Boolean);
  const retryLines = [
    "      202: unknown",
    "      403: JobApiError<'forbidden'>",
    `      ${overrides.retry404 ?? "404: JobApiError<'not_found'>"}`,
    `      ${overrides.retry409 ?? "409: JobApiError<'job_not_retryable'>"}`,
    overrides.retry422 ? `      ${overrides.retry422}` : null,
    overrides.retry429 !== null ? `      ${overrides.retry429 ?? `429: JobApiError<${rateLimit}>`}` : null,
  ].filter(Boolean);
  return `${errorType}
${prefix}
export interface JobWriteOperations {
  '/v1/jobs': {
    method: 'POST'
    responses: {
${createLines.join("\n")}
    }
  }
  '/v1/jobs/{id}/retry': {
    method: 'POST'
    responses: {
${retryLines.join("\n")}
    }
  }
}
`;
}

test("workers/api/job-contract.ts refusal codes match workers/api/openapi.json", () => {
  const result = verifyJobContract(OPENAPI_SPEC, CONTRACT_SOURCE);
  assert.equal(result.ok, true, result.output);
});

test("rejects missing, commented-out, widened, misplaced, and invalid refusal codes", () => {
  const catalog = codesByStatus(OPENAPI_SPEC);
  const codes422 = catalog.get("422");
  const codes429 = catalog.get("429");
  const dropFirst422 = literalUnion(codes422.slice(1), "'");
  const dropFirst429 = literalUnion(codes429.slice(1), "'");

  const specWithNew422 = structuredClone(OPENAPI_SPEC);
  specWithNew422["x-error-codes"].synthetic_refusal_422 = {
    statuses: [422],
    meaning: "Synthetic 422 code.",
    retryable: false,
  };
  const specWithoutRetry429 = structuredClone(OPENAPI_SPEC);
  delete specWithoutRetry429.paths["/v1/jobs/{id}/retry"].post.responses["429"];

  const invalidCases = [
    [
      "create422 left in comment",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        create422: `422: JobApiError</* '${codes422[0]}' | */ ${dropFirst422}>`,
      }),
      new RegExp(`missing: "${codes422[0]}"`),
    ],
    [
      "create429 left in comment",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        create429: `429: JobApiError</* '${codes429[0]}' | */ ${dropFirst429}>`,
      }),
      new RegExp(`missing: "${codes429[0]}"`),
    ],
    [
      "retry429 left in comment",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        retry429: `429: JobApiError</* '${codes429[0]}' | */ ${dropFirst429}>`,
      }),
      new RegExp(`missing: "${codes429[0]}"`),
    ],
    [
      "retry422 undocumented status",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        retry422: `422: JobApiError<'${codes422[0]}'>`,
      }),
      /undocumented: "422"/,
    ],
    [
      "misplaced rate_limit_exceeded on retry 404",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        retry404: "404: JobApiError<'not_found' | 'rate_limit_exceeded'>",
      }),
      /error\.code not published for this status in openapi\.json/,
    ],
    [
      "wide JobApiError Code | (string & {})",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        errorType:
          "export type JobApiError<Code extends string = string> = { error: { code: Code | (string & {}); message: string; retryable: boolean; request_id: string } }",
      }),
      /job-contract\.ts refusal codes differ from openapi\.json x-error-codes/,
    ],
    [
      "any error code",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        errorType:
          "export type JobApiError<Code extends string = string> = { error: { code: any; message: string; retryable: boolean; request_id: string } }",
      }),
      /error\.code must not be any/,
    ],
    [
      "never refusal code",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        create429: "429: JobApiError<never>",
      }),
      /error\.code missing, optional, or never/,
    ],
    [
      "optional error code",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        errorType:
          "export type JobApiError<Code extends string = string> = { error: { code?: Code; message: string; retryable: boolean; request_id: string } }",
      }),
      /error\.code missing, optional, or never/,
    ],
    [
      "optional refusal status",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, {
        create429: `429?: JobApiError<${literalUnion(codes429, "'")}>`,
      }),
      /error status must not be optional/,
    ],
    [
      "removed create 422 status",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, { create422: null }),
      /job-contract\.ts refusal codes differ from openapi\.json x-error-codes/,
    ],
    [
      "removed create 429 status",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, { create429: null }),
      /job-contract\.ts refusal codes differ from openapi\.json x-error-codes/,
    ],
    [
      "removed retry 429 status",
      OPENAPI_SPEC,
      fixtureContract(OPENAPI_SPEC, { retry429: null }),
      /job-contract\.ts refusal codes differ from openapi\.json x-error-codes/,
    ],
    [
      "openapi.json adds a new 422 code",
      specWithNew422,
      fixtureContract(OPENAPI_SPEC),
      /missing: "synthetic_refusal_422"/,
    ],
    [
      "openapi.json drops retry 429 status",
      specWithoutRetry429,
      fixtureContract(OPENAPI_SPEC),
      /undocumented: "429"/,
    ],
  ];

  for (const [label, spec, source, expected] of invalidCases) {
    const result = verifyJobContract(spec, source);
    assert.equal(result.ok, false, `${label}: expected tsc to fail`);
    assert.match(result.output, expected, `${label}: unexpected tsc output:\n${result.output}`);
  }
});

test("accepts equivalent TypeScript forms", () => {
  const catalog = codesByStatus(OPENAPI_SPEC);
  const codes422 = catalog.get("422");
  const codes429 = catalog.get("429");

  const validCases = [
    [
      "semicolon after retry 409",
      fixtureContract(OPENAPI_SPEC, {
        retry409: "409: JobApiError<'job_not_retryable'>;",
      }),
    ],
    [
      "shared 429 type alias",
      fixtureContract(OPENAPI_SPEC, {
        prefix: `type JobRateLimitCode = ${literalUnion(codes429, "'")}\n`,
        create429: "429: JobApiError<JobRateLimitCode>",
        retry429: "429: JobApiError<JobRateLimitCode>",
      }),
    ],
    [
      "double quotes and type alias export",
      `export type JobApiError<Code extends string = string> = {
  error: { code: Code; message: string; retryable: boolean; request_id: string };
};
type CreateRefusalTuple = [${codes422.map((code) => JSON.stringify(code)).join(", ")}];
type RateLimitCode = ${literalUnion(codes429, '"')};
export type JobWriteOperations = {
  "/v1/jobs": {
    method: "POST";
    responses: {
      202: unknown;
      400: JobApiError;
      422: Readonly<{ error: { code: CreateRefusalTuple[number]; message: string; retryable: boolean; request_id: string } }>;
      429: JobApiError<"${codes429[0]}"> | JobApiError<Exclude<RateLimitCode, "${codes429[0]}">>;
    };
  };
  "/v1/jobs/{id}/retry": {
    method: "POST";
    responses: {
      202: unknown;
      403: JobApiError<"forbidden">;
      404: JobApiError<"not_found">;
      409: JobApiError<"job_not_retryable">;
      "429": JobWriteOperations["/v1/jobs"]["responses"][429];
    };
  };
};
`,
    ],
  ];

  for (const [label, source] of validCases) {
    const result = verifyJobContract(OPENAPI_SPEC, source);
    assert.equal(result.ok, true, `${label}: expected tsc to pass:\n${result.output}`);
  }
});
