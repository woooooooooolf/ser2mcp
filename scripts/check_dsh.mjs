// 仅用于本地验收。显式指定可信 DSH resources/app 目录和已校验的本平台解压目录。
// node --expose-internals scripts/check_dsh.mjs <resources/app> <package>
import assert from 'node:assert/strict'
import * as fs from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { setTimeout as sleep } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'

const name = 'dsh-ser2mcp'
const prefix = 'mcp__ser2mcp__'
const guides = ['ser2mcp-file-transfer', 'ser2mcp-usage']
const read = file => fs.readFileSync(file, 'utf8')
const json = file => JSON.parse(read(file))

// 在首次导入 DSH 之前隔离用户目录、profile、包管理器和工作目录。
function isolate(home) {
  const keep = /^(systemroot|windir|comspec|systemdrive|pathext|processor_architecture|number_of_processors|path|lang)$/i
  for (const k of Object.keys(process.env)) if (!keep.test(k)) delete process.env[k]
  const env = {
    HOME: home, USERPROFILE: home, DSH_HOME: join(home, '.dsh'), DSH_AGENTS_HOME: join(home, '.agents'),
    APPDATA: join(home, 'appdata'), LOCALAPPDATA: join(home, 'local'), PNPM_HOME: join(home, 'pnpm'),
    TMPDIR: join(home, 'tmp'), TEMP: join(home, 'tmp'), TMP: join(home, 'tmp'),
  }
  for (const dir of Object.values(env)) fs.mkdirSync(dir, { recursive: true })
  Object.assign(process.env, env, { RUST_LOG: 'error' })
  process.chdir(home)
  return { ...env, CI: 'true', npm_config_offline: 'true', npm_config_ignore_scripts: 'true',
    npm_config_registry: 'https://127.0.0.1:1/', npm_config_store_dir: join(home, 'store') }
}

async function until(test, message) {
  const end = Date.now() + 15000
  while (Date.now() < end) {
    if (await test()) return
    await sleep(30)
  }
  throw new Error(message)
}

const tools = ctx => ctx.tools.getAll().filter(t => t.name.startsWith(prefix))
const skills = ctx => ctx.skills.list({ cwd: process.cwd() })

async function verify(ctx, fixture) {
  await until(() => tools(ctx).length === 14, '未发现完整的 14 个串口工具')
  assert.deepEqual(ctx.mcpManager.list().map(s => s.name), ['ser2mcp'])
  assert.throws(() => ctx.mcpManager.register('ser2mcp', { transport: 'stdio', command: 'unused' }),
    /already configured or registered/)
  assert.deepEqual((await skills(ctx)).map(s => s.name), guides)
  for (const id of guides) {
    const skill = await ctx.skills.get(id)
    assert.equal(skill.provider, 'ser2mcp-skills')
    assert.ok(skill.content.includes('Ser2McpResponseV1') && skill.content.includes(prefix))
  }

  // 只查询未打开的端口和估算自建测试文件。未知字段必须在任何设备操作之前被拒绝。
  const exec = () => ({ signal: AbortSignal.timeout(5000) })
  const query = ctx.tools.get(prefix + 'uart_available')
  const status = await query.execute({ port: 'SER2MCP_UNOPENED_TEST' }, exec())
  assert.equal(status.structuredContent.result.open, false)
  assert.deepEqual(JSON.parse(query.output.render({}, status)[0].text), status.structuredContent)
  const estimate = await ctx.tools.get(prefix + 'uart_send_estimate').execute({
    path: fixture, mode: 'text', chunk_size: 64, gap_ms: 250, baudrate: 115200,
  }, exec())
  assert.equal(estimate.structuredContent.result.est_sent_bytes, 3)
  assert.equal(estimate.structuredContent.result.est_time_ms, 0)
  for (const tool of tools(ctx)) {
    await assert.rejects(tool.execute({ __unknown: true }, exec()), error => {
      assert.equal(error.code, 'MCP_TOOL_ERROR')
      const body = JSON.parse(error.message)
      assert.equal(body.ok, false)
      assert.equal(body.error.code, 'invalid_argument')
      assert.equal(body.error.written, 0)
      assert.equal(body.error.device_error, null)
      return true
    })
  }
}

// 模拟旧用户级目录在 agent 作用域内覆盖组合包。只向临时根目录写入一条假技能。
async function checkShadowing(ctx, home, load) {
  const { createScope } = await load('dsh-scope')
  const key = {}
  const scope = createScope(ctx, key)
  const legacy = join(home, 'legacy')
  const id = guides[0]
  fs.mkdirSync(join(legacy, 'skills', id), { recursive: true })
  fs.writeFileSync(join(legacy, 'skills', id, 'SKILL.md'), '---\nname: ' + id + '\ndescription: Old copy\n---\nOld copy\n')
  try {
    await scope.ctx.plugin(await load('dsh-skill-filesystem'), {
      providerName: 'legacy-test', dshHome: legacy, agentsHome: join(legacy, 'agents'), watch: false,
    })
    assert.equal((await ctx.skills.get(id, { scope: key, cwd: home })).provider, 'legacy-test')
  } finally {
    await scope.dispose()
  }
  assert.equal((await ctx.skills.get(id, { scope: key, cwd: home })).provider, 'ser2mcp-skills')
  console.log('PASS detected legacy skill shadowing and recovered bundle skill')
}

async function test(home, app, source) {
  const env = isolate(home)
  const pkg = join(home, '解压目录 with spaces')
  assert.ok(fs.existsSync(join(source, 'package.json')), '请传入含 package.json 的解压目录')
  fs.cpSync(source, pkg, { recursive: true })
  const manifest = json(join(pkg, 'package.json'))
  assert.equal(manifest.name, name)
  assert.equal(manifest.private, true)
  assert.deepEqual(manifest.dsh.bundle.platforms, [process.platform])
  assert.equal(manifest.scripts, undefined)
  assert.equal(manifest.dependencies, undefined)
  const native = process.platform === 'win32' ? 'ser2mcp.exe' : 'ser2mcp'
  assert.equal(manifest.exports['./native'], './' + native)
  assert.ok(fs.lstatSync(join(pkg, native)).isFile())
  assert.equal(manifest.dsh.bundle.patch, './cordis.patch.yml')
  const patch = new URL('../integrations/dsh/cordis.patch.yml', import.meta.url)
  assert.equal(read(join(pkg, 'cordis.patch.yml')).replaceAll('\r\n', '\n'), read(patch).replaceAll('\r\n', '\n'))
  const fixture = join(home, 'three bytes.txt')
  fs.writeFileSync(fixture, '123')
  const anchor = join(app, 'dsh', 'node_modules', '@deepseek-ai', 'dsh', 'package.json')
  const pnpm = join(app, 'runtime', 'primary-runtime', 'dependencies', 'pnpm', 'bin', 'pnpm.cjs')
  assert.ok(fs.existsSync(anchor) && fs.existsSync(pnpm), '请核对 DSH resources/app 目录')
  const require = createRequire(join(app, 'dsh', 'package.json'))
  const load = id => import(pathToFileURL(require.resolve('@deepseek-ai/' + id)).href)
  const { Context } = await load('cordis')
  const boot = await load('dsh-app-boot')
  const dir = join(home, 'desktop')
  boot.initProfile(dir, [])
  const config = join(dir, 'cordis.yml')
  fs.writeFileSync(config, '[]\n')
  const profile = {
    name: 'desktop', dir, home, cwd: home, startedBundles: [], overlayPaths: [], telemetryDisabledEnv: '1',
    patchPath: join(dir, 'cordis.patch.yml'), installAnchor: anchor,
    packageManager: { command: process.execPath, args: [pnpm], env },
  }

  const ctx = new Context()
  try {
    for (const service of ['dsh-session-data-persisted', 'dsh-session-projection', 'dsh-system-prompt', 'dsh-tools', 'dsh-skill']) {
      await ctx.plugin((await load(service)).default)
    }
    const { NativeToolRegistry } = await load('dsh-tools/pipeline')
    ctx.tools.setRoot(new NativeToolRegistry())
    await ctx.plugin((await load('dsh-mcp-manager')).default, {})
    ctx.baseUrl = pathToFileURL(dir).href + '/'
    ctx.provide('profileContext', profile)
    await ctx.plugin((await load('cordis-plugin-loader')).default)
    await ctx.plugin((await load('dsh-plugin-manager')).default, {
      registry: env.npm_config_registry, fallbackRegistries: [], idleTimeoutMs: 30000,
    })
    const pm = ctx.pluginManager
    const inspected = await pm.inspect(pkg)
    assert.equal(inspected.status, 'accepted', JSON.stringify(inspected))
    assert.equal(inspected.bundle, true)
    assert.equal(inspected.version, manifest.version)
    await pm.installBundle(pkg, { enabled: true })
    assert.equal((await pm.inspect(pkg)).problem, 'already-installed')
    const [bundle] = await pm.listBundles({ names: [name] })
    assert.ok(bundle.installed && bundle.enabled && bundle.meta.title.en && bundle.meta.title.zh && bundle.meta.icon)
    console.log('DSH', boot.getDshRuntimeVersion(), 'installed', name, manifest.version)

    // 不启用 HMR。切换组合包后，重新读取这个临时 profile 进行加载。
    for (const phase of ['install', 're-enable']) {
      if (phase === 're-enable') await pm.setBundleEnabled(name, true)
      const entry = await boot.mountRootInclude(ctx, config, boot.readProfilePatches('dsh', profile), pathToFileURL(anchor).href)
      await ctx.loader.await()
      await verify(ctx, fixture)
      if (phase === 'install') await checkShadowing(ctx, home, load)
      await pm.setBundleEnabled(name, false)
      await entry.fiber.dispose()
      await until(async () => !tools(ctx).length && !(await skills(ctx)).length && !ctx.mcpManager.list().length,
        '停用后工具、技能或服务未撤回')
      assert.equal(boot.readProfilePatches('dsh', profile).length, 0)
      console.log('PASS', phase, '14 tools, 2 skills, structured results, errors and disable')
    }
    await pm.removeBundle(name)
    const after = json(join(dir, 'package.json'))
    assert.ok(!after.dsh.profile.bundles.includes(name) && !after.dependencies?.[name])
    assert.ok(fs.existsSync(join(pkg, manifest.exports['./native'])))
    console.log('PASS removed the test registration and retained the linked directory')
  } finally {
    await ctx.fiber.dispose()
  }
}

if (process.argv.length !== 4) {
  console.error('node --expose-internals scripts/check_dsh.mjs <DSH resources/app> <可信的本平台解压目录>')
  process.exitCode = 2
} else {
  const [app, source] = process.argv.slice(2).map(p => fs.realpathSync(p))
  const cwd = process.cwd()
  const temp = fs.realpathSync(tmpdir())
  const home = fs.mkdtempSync(join(temp, 'ser2mcp-dsh-'))
  try {
    await test(home, app, source)
  } finally {
    process.chdir(cwd)
    assert.ok(fs.lstatSync(home).isDirectory() && dirname(fs.realpathSync(home)) === temp)
    fs.rmSync(home, { recursive: true, force: true, maxRetries: 4 })
  }
}
