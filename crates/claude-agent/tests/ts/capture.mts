// Runs the real TS Agent SDK with a capturing spawnClaudeCodeProcess and prints, per case,
// the argv, selected env and the initialize control_request it sends.
// Usage: tsx capture.mts <happy repo root>
import { PassThrough } from 'node:stream';
const root = process.argv[2];
for (const k of ['CLAUDE_CODE_ENTRYPOINT', 'DEBUG_CLAUDE_AGENT_SDK', 'DEBUG', 'CLAUDE_AGENT_SDK_VERSION']) delete process.env[k];
const sdk = await import(`${root}/node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs`);
const { z } = await import(`${root}/node_modules/zod/index.js`);

const noop = async () => ({});
const allow = async (_t: string, input: any) => ({ behavior: 'allow', updatedInput: input });
const server = sdk.createSdkMcpServer({ name: 'tools', version: '1.0.0', tools: [sdk.tool('add', 'Add', { a: z.number() }, async () => ({ content: [] }))] });

const cases: Record<string, any> = {
  minimal: {},
  common: { model: 'opus', fallbackModel: 'sonnet', effort: 'high', maxTurns: 3, maxBudgetUsd: 1.5, allowedTools: ['Read', 'Bash(ls:*)'], disallowedTools: ['Write'], tools: ['Read', 'Bash'], resume: 'abc', permissionMode: 'plan', canUseTool: allow, cwd: '/tmp' },
  thinking_adaptive: { thinking: { type: 'adaptive', display: 'summarized' } },
  thinking_budget: { thinking: { type: 'enabled', budgetTokens: 2048 } },
  max_thinking_zero: { maxThinkingTokens: 0 },
  prompt_custom: { systemPrompt: 'You are terse.' },
  prompt_preset: { systemPrompt: { type: 'preset', preset: 'claude_code', append: 'Extra rules', excludeDynamicSections: true } },
  prompt_parts: { systemPrompt: ['a', 'b'] },
  mcp: { mcpServers: { fs: { type: 'stdio', command: 'mcp-fs', args: ['--root', '/'] }, web: { type: 'http', url: 'http://127.0.0.1:9/mcp', headers: { A: 'b' } }, tools: server } },
  sandbox_settings: { sandbox: { enabled: true }, settings: { model: 'x' } },
  skills_agents_hooks: { skills: ['pdf', 'docx'], allowedTools: ['Read'], agents: { rev: { description: 'reviewer', prompt: 'review' } }, hooks: { PreToolUse: [{ matcher: 'Bash', hooks: [noop, noop], timeout: 5 }], Stop: [{ hooks: [noop] }] } },
  misc: { extraArgs: { 'foo-bar': 'x', flag: null }, additionalDirectories: ['/a', '/b'], plugins: [{ type: 'local', path: '/plug' }], forkSession: true, sessionId: 'sid', persistSession: false, includePartialMessages: true, includeHookEvents: true, strictMcpConfig: true, settingSources: ['user', 'project'], betas: ['context-1m-2025-08-07'], outputFormat: { type: 'json_schema', schema: { type: 'object' } }, debug: true, title: 'T', promptSuggestions: true, agentProgressSummaries: false, forwardSubagentText: true, planModeInstructions: 'plan!', allowDangerouslySkipPermissions: true, enableFileCheckpointing: true, resumeSessionAt: 'u1', continue: true, agent: 'rev', taskBudget: { total: 1000 }, toolConfig: { askUserQuestion: { previewFormat: 'markdown' } } },
  tools_empty: { tools: [] },
  tools_preset: { tools: { type: 'preset', preset: 'claude_code' } },
  skills_all: { skills: 'all' },
  env_replace: { env: { ONLY: '1', NODE_OPTIONS: 'x', DEBUG: '1' } },
};

const out: Record<string, any> = {};
for (const [name, opts] of Object.entries(cases)) {
  let captured: any;
  const done = new Promise<void>((resolve) => {
    const options = {
      ...opts,
      pathToClaudeCodeExecutable: '/fake/claude',
      spawnClaudeCodeProcess: (spawn: any) => {
        const stdin = new PassThrough();
        const stdout = new PassThrough();
        let buf = '';
        stdin.on('data', (d: Buffer) => {
          buf += d.toString();
          let i;
          while ((i = buf.indexOf('\n')) >= 0) {
            const line = buf.slice(0, i); buf = buf.slice(i + 1);
            const msg = JSON.parse(line);
            if (msg.type === 'control_request' && msg.request.subtype === 'initialize') {
              const env = spawn.env;
              const keep = ['CLAUDE_CODE_ENTRYPOINT', 'CLAUDE_AGENT_SDK_VERSION', 'CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING', 'CLAUDE_CODE_QUESTION_PREVIEW_FORMAT', 'NODE_OPTIONS', 'DEBUG', 'ONLY'];
              captured = { command: spawn.command, args: spawn.args, cwd: spawn.cwd ?? null, env: Object.fromEntries(keep.filter((k) => k in env).map((k) => [k, env[k]])), envCount: Object.keys(env).length, initialize: msg.request };
              stdout.write(JSON.stringify({ type: 'control_response', response: { subtype: 'success', request_id: msg.request_id, response: {} } }) + '\n');
              resolve();
            }
          }
        });
        const proc: any = { stdin, stdout, killed: false, exitCode: null, kill() { proc.killed = true; stdout.end(); return true; }, on() { return proc; }, once() { return proc; }, off() { return proc; } };
        return proc;
      },
    };
    async function* never() { await new Promise(() => {}); }
    const q = sdk.query({ prompt: never(), options });
    q.initializationResult().catch(() => {});
    setTimeout(() => resolve(), 3000);
    done.then(() => q.close());
  });
  await done;
  out[name] = captured ?? { error: 'no initialize captured' };
}
console.log(JSON.stringify(out, null, 1));
process.exit(0);
