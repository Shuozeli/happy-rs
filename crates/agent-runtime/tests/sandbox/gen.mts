// TS buildSandboxRuntimeConfig on fixed cases. Usage: tsx gen.mts <happy root>
const root = process.argv[2];
const { buildSandboxRuntimeConfig } = await import(`${root}/packages/happy-cli/src/sandbox/config.ts`);
const { SandboxConfigSchema } = await import(`${root}/packages/happy-cli/src/persistence.ts`);
const cases = [
  {},
  { enabled: true, sessionIsolation: 'strict', networkMode: 'blocked' },
  { sessionIsolation: 'workspace', workspaceRoot: '~/work', extraWritePaths: ['/tmp', 'build', '~/cache'] },
  { sessionIsolation: 'custom', customWritePaths: ['out', '/abs'], networkMode: 'custom', allowedDomains: ['a.com'], deniedDomains: ['b.com'], allowLocalBinding: false },
  { denyReadPaths: ['~', '../secret'], denyWritePaths: ['.env', '/etc'] },
];
console.log(JSON.stringify(cases.map((c) => ({ input: c, output: buildSandboxRuntimeConfig(SandboxConfigSchema.parse(c), '/work/proj') }))));
