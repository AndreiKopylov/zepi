import {piDirectory, runtimeRoot as root} from '../paths.mjs';
import {ModelRuntime, SettingsManager, readStoredCredential, FileSettingsStorage, AuthStorage, ReadOnlyAuthStorage, ModelConfig, getSupportedThinkingLevels, resolveModelScopeFromModels, piManifest} from './embed.mjs';
import { readFile, readdir, writeFile, mkdir, chmod, rename, mkdtemp, rm, access } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { homedir } from "node:os";
import lockfile from "proper-lockfile";
import { isDeepStrictEqual } from "node:util";
import { installBrowse, repairBrowse, updateBrowse, checkBrowseUpdate, browseStatus, pairBrowse, setBrowseSettings, writeBrowseMcp, removeBrowseMcp, ensureBrowseMcp, restartBrowseRelay } from "../browser/browse.mjs";
import { defaultBrowseDirectory } from "../browser/config.mjs";
import {httpProxyStatus, mergeHttpProxy, PiHttpSettingsError} from './http-settings.mjs';
import {refreshModelCatalogs} from './model-catalog.mjs';
import {connectionRevision, projectConnections, isChatModel, normalizeModelIds, connectionEndpoint, fetchConnectionModels, resolveDraftKey, specEntry} from './custom-models.mjs';

import {agentSettings, updateAgentSettings, RoleError} from './agent-roles.mjs';

export class PiConfigError extends Error {}

// Use pi's own locked credential store and models.json validator. These internal
// APIs are audited against the exact bundled version, not reimplemented here.
const manifest = piManifest;
export const bundledVersion = manifest.version;
if (bundledVersion !== "1.11.0") throw new PiConfigError("Zepi requires bundled pi 1.11.0. Run setup:acp.");

async function readJson(path, fallback = {}) {
  try { return JSON.parse(await readFile(path, "utf8")); }
  catch (error) { if (error.code === "ENOENT") return fallback; throw new PiConfigError("Invalid configuration file format. The file was not changed."); }
}
async function atomicJson(path, value) {
  await mkdir(dirname(path), { recursive: true, mode: 0o700 });
  const temporary = `${path}.${process.pid}.${crypto.randomUUID()}.tmp`;
  try {
    await writeFile(temporary, JSON.stringify(value, null, 2) + "\n", { mode: 0o600 });
    await rename(temporary, path);
    await chmod(path, 0o600);
  } finally { await rm(temporary, { force: true }); }
}
function text(value, label) {
  if (typeof value !== "string" || !value.trim() || value.length > 8192) throw new PiConfigError(`${label} is required and must be at most 8192 characters.`);
  return value.trim();
}
function providerId(value) {
  const id = text(value, "Provider ID");
  if (!/^[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}$/.test(id)) throw new PiConfigError("Provider IDs may only contain letters, numbers, dots, hyphens, and underscores.");
  return id;
}

function sameOrigin(baseUrl, target) {
  try { return new URL(baseUrl).origin === new URL(target).origin; }
  catch { return false; }
}

export function createPiSettings(directory = piDirectory(root), sourceDirectory = join(homedir(), ".pi/agent")) {
  const authPath = join(directory, "auth.json");
  const modelsPath = join(directory, "models.json");
  const settings = () => SettingsManager.create(directory, directory, { projectTrusted: false });
  const runtime = () => ModelRuntime.create({ authPath, modelsPath, allowModelNetwork: false });
  const validateModels = async (path) => {
    const config = await ModelConfig.load(path);
    if (config.getError()) throw new PiConfigError("models.json did not pass pi validation. Check the provider, model, and API fields.");
    return config;
  };
  const checkProviders = async providers => {
    await mkdir(directory, { recursive: true, mode: 0o700 });
    const temporary = await mkdtemp(join(directory, ".models-validation-"));
    try {
      const path = join(temporary, "models.json");
      await atomicJson(path, { providers });
      await validateModels(path);
      const check = await ModelRuntime.create({ authPath, modelsPath: path, refreshOnCreate: false, allowModelNetwork: false });
      if (check.getError()) throw new PiConfigError("Invalid custom model API, URL, or parameters. Configuration was not changed.");
      return check;
    } finally { await rm(temporary, { recursive: true, force: true }); }
  };

  async function browserStatus() {
    const config = (await readJson(join(directory, "settings.json"), {})).zepi?.browser ?? {};
    return { backend: "browse", browseCli: config.browseCli ?? "", browseDir: config.browseDir ?? defaultBrowseDirectory(directory), browseTools: config.browseTools === "plain" ? "plain" : "execute" };
  }

  async function themeNames() {
    try {
      const entries = await readdir(join(directory, "themes"), { withFileTypes: true });
      const names = entries.filter(entry => entry.isFile() && entry.name.endsWith(".json") && entry.name.length > 5)
        .map(entry => entry.name.slice(0, -5)).sort();
      if (names.includes("zepi-light") && names.includes("zepi-dark")) names.unshift("zepi-light/zepi-dark");
      return names;
    } catch {
      return [];
    }
  }

  async function status(refreshModels = false) {
    const manager = settings();
    let defaultTools;
    try { defaultTools = manager.getDefaultTools(); } catch { defaultTools = []; }
    if (manager.drainErrors().length) throw new PiConfigError("Unable to read pi settings.json. Fix the configuration and try again.");
    const validated = await validateModels(modelsPath);
    const modelRuntime = await runtime();
    if (modelRuntime.getError()) throw new PiConfigError("Invalid pi model configuration. Fix models.json and try again.");
    const modelCatalogNotice = refreshModels ? await refreshModelCatalogs(modelRuntime, true) : '';
    if (refreshModels) await atomicJson(join(directory, ".zepi-catalog-refresh"), Date.now());
    const credentials = await new ReadOnlyAuthStorage(authPath).list();
    const patterns = manager.getEnabledModels() ?? [];
    const enabledRefs = patterns.length ? new Set(resolveModelScopeFromModels(patterns, modelRuntime.getModels()).scopedModels
      .map(({model}) => `${model.provider}/${model.id}`)) : null;
    const customIds = new Set(validated.providers.keys());
    const credentialSource = provider => {
      const stored = credentials.find(entry => entry.providerId === provider.id)?.type;
      if (stored) return stored;
      const inline = validated.providers.get(provider.id)?.apiKey;
      if (typeof inline === "string" && inline.trim()) {
        const value = inline.trim();
        return value.startsWith("$") ? `models.json $${value.slice(1)}` : "models.json";
      }
      return modelRuntime.getProviderAuthStatus(provider.id).configured ? "environment" : "none";
    };
    const providers = [], keyProviders = [], oauthProviders = [];
    for (const provider of modelRuntime.getProviders()) {
      const { id, name = id } = provider;
      const custom = customIds.has(id);
      const configured = modelRuntime.hasConfiguredAuth(id);
      if (!custom && !configured) {
        if (provider.auth.apiKey) keyProviders.push({ id, name });
        if (provider.auth.oauth?.login) oauthProviders.push({ id, name });
        continue;
      }
      const credential = credentials.find(entry => entry.providerId === id);
      const state = modelRuntime.getProviderAuthStatus(id);
      providers.push({ id, name, custom,
        credential: credential?.type ?? (configured ? state.source ?? "configured" : "none"),
        credentialSource: credentialSource(provider),
        models: modelRuntime.getModels(id).map(model => ({ id: model.id, name: model.name,
          enabled: enabledRefs ? enabledRefs.has(`${id}/${model.id}`) : true,
          thinkingLevels: getSupportedThinkingLevels(model) })) });
    }
    providers.sort((a, b) => Number(a.custom) - Number(b.custom) || a.name.localeCompare(b.name));
    keyProviders.sort((a, b) => a.name.localeCompare(b.name));
    oauthProviders.sort((a, b) => a.name.localeCompare(b.name));
    return { version: bundledVersion, adapterVersion: "0.9.4", directory, modelCatalogNotice,
      defaultProvider: manager.getDefaultProvider() ?? "",
      defaultModel: manager.getDefaultModel() ?? "",
      defaultThinkingLevel: manager.getDefaultThinkingLevel() ?? "off",
      enabledModels: patterns,
      subagents: await agentSettings(directory, defaultTools),
      theme: manager.getGlobalSettings().theme ?? null,
      themes: await themeNames(),
      defaultTools: (await readJson(join(directory, "settings.json"))).defaultTools ?? null,
      defaultToolsEffective: defaultTools ?? null,
      httpProxy: httpProxyStatus(manager.getGlobalSettings()),
      browser: await browserStatus(),
      customConnections: projectConnections(validated.providers, modelRuntime),
      providers, keyProviders, oauthProviders, update: await readJson(join(directory, "pi-update.json"), null) };
  }

  async function execute(request) {
    const operation = request?.operation ?? "status";
    await mkdir(directory, { recursive: true, mode: 0o700 });
    if (!["custom-connection", "import-connection", "remove-connection", "custom-model", "import",
      "key", "remove-key", "defaults", "enabled-models"].includes(operation)) return run(request, operation);
    const release = await lockfile.lock(modelsPath, {
      realpath: false, retries: {retries: 40, minTimeout: 100, maxTimeout: 250},
    }).catch(error => {
      if (error.code === "ELOCKED") throw new PiConfigError("Another window is updating connections. Try again.");
      throw error;
    });
    try { return await run(request, operation); }
    finally { await release(); }
  }

  async function run(request, operation) {
    if (operation === "theme-status") return status();
    let authRuntime;
    const guardOrigin = async (id, current, baseUrl) => {
      if (sameOrigin(current?.baseUrl, baseUrl)) return;
      authRuntime ??= await runtime();
      const auth = authRuntime.getProviderAuthStatus(id);
      if (auth.configured || auth.source === "stored" || current?.apiKey || current?.headers
        || current?.models?.some(model => model.headers)) {
        throw new PiConfigError("Use a new provider ID for a different server. Saved credentials cannot be transferred.");
      }
    };
    if (['subagent-policy','subagent-save','subagent-remove'].includes(operation)) {
      const {providers} = await status();
      try { await updateAgentSettings(directory, request, providers); }
      catch (error) {
        throw new PiConfigError(error instanceof RoleError ? error.message : 'Unable to save subagent settings. Check the configuration and permissions.');
      }
    } else if (operation === 'http-proxy') {
      new FileSettingsStorage(directory, directory).withLock('global', current => {
        try { return JSON.stringify(mergeHttpProxy(current ? JSON.parse(current) : {}, request.proxy, request.expected), null, 2) + '\n'; }
        catch (error) { throw new PiConfigError(error instanceof PiHttpSettingsError ? error.message : 'Unable to read global HTTP proxy settings. Repair settings.json before saving.'); }
      });
      await chmod(join(directory, 'settings.json'), 0o600);
    } else if (operation === "theme") {
      if (!(await themeNames()).includes(request.theme)) throw new PiConfigError("Theme not found. Refresh the theme list.");
      for (const name of request.theme.split("/")) {
        const theme = await readJson(join(directory, "themes", name + ".json"));
        if (!theme.colors || typeof theme.colors !== "object" || Array.isArray(theme.colors)) {
          throw new PiConfigError("Invalid pi theme. Check the theme file before selecting it.");
        }
      }
      new FileSettingsStorage(directory, directory).withLock("global", current => {
        const value = current ? JSON.parse(current) : {};
        if ((value.theme ?? null) !== (request.expected ?? null)) {
          throw new PiConfigError("Theme changed while this page was open. Refresh the theme list.");
        }
        value.theme = request.theme;
        return JSON.stringify(value, null, 2) + "\n";
      });
      await chmod(join(directory, "settings.json"), 0o600);
    } else if (operation === "tool-defaults") {
      const selected = request.tools;
      if (selected !== null && (!Array.isArray(selected) || selected.length > 256
        || selected.some(name => typeof name !== 'string' || !/^[+-]?[A-Za-z0-9_*][A-Za-z0-9_.*-]{0,255}$/.test(name)))) {
        throw new PiConfigError('Enter comma-separated tool names, optional + or - prefixes, or [] for no default file tools.');
      }
      new FileSettingsStorage(directory, directory).withLock('global', current => {
        const value = current ? JSON.parse(current) : {};
        if (JSON.stringify(value.defaultTools ?? null) !== JSON.stringify(request.expected ?? null)) {
          throw new PiConfigError('Tool defaults changed while this page was open. Reload the page before saving.');
        }
        if (selected === null) delete value.defaultTools;
        else value.defaultTools = selected;
        return JSON.stringify(value, null, 2) + '\n';
      });
      await chmod(join(directory, 'settings.json'), 0o600);
    } else if (operation === "browser-set") {
      const backend = request.backend, browseCli = request.browseCli;
      if (backend !== undefined && backend !== "browse") throw new PiConfigError("Backend must be browse.");
      if (browseCli !== undefined && typeof browseCli !== "string") throw new PiConfigError("Browse CLI must be a path.");
      new FileSettingsStorage(directory, directory).withLock("global", current => {
        const value = current ? JSON.parse(current) : {};
        const browser = { ...value.zepi?.browser };
        if (backend !== undefined) browser.backend = backend;
        if (browseCli !== undefined) { if (browseCli.trim()) browser.browseCli = browseCli.trim(); else delete browser.browseCli; }
        if (request.browseDir !== undefined) browser.browseDir = request.browseDir;
        if (request.browseTools !== undefined) browser.browseTools = request.browseTools;
        value.zepi = { ...value.zepi, browser };
        return JSON.stringify(value, null, 2) + "\n";
      });
      await chmod(join(directory, "settings.json"), 0o600);
      return status();
    } else if (operation === "browse-status") {
      const bs = await browserStatus();
      await ensureBrowseMcp(directory, bs.browseDir, bs.browseTools);
      return browseStatus(bs.browseDir, bs.browseTools);
    } else if (operation === "browse-install") {
      const dir = request.dir || (await browserStatus()).browseDir;
      await installBrowse(dir);
      const tools = (await browserStatus()).browseTools;
      await writeBrowseMcp(directory, dir, tools);
      new FileSettingsStorage(directory, directory).withLock("global", current => {
        const value = current ? JSON.parse(current) : {};
        value.zepi = { ...value.zepi, browser: { ...value.zepi?.browser, browseDir: dir, backend: "browse" } };
        return JSON.stringify(value, null, 2) + "\n";
      });
      return browseStatus(dir, tools);
    } else if (operation === "browse-repair") {
      const { browseDir, browseTools } = await browserStatus();
      await repairBrowse(browseDir);
      await ensureBrowseMcp(directory, browseDir, browseTools);
      return browseStatus(browseDir, browseTools);
    } else if (operation === "browse-check-update") {
      return checkBrowseUpdate((await browserStatus()).browseDir);
    } else if (operation === "browse-update") {
      const dir = (await browserStatus()).browseDir;
      await updateBrowse(dir);
      const tools = (await browserStatus()).browseTools;
      await writeBrowseMcp(directory, dir, tools);
      return browseStatus(dir, tools);
    } else if (operation === "browse-pair") {
      return { code: await pairBrowse((await browserStatus()).browseDir) };
    } else if (operation === "browse-settings") {
      const dir = (await browserStatus()).browseDir;
      if (!(await browseStatus(dir)).installed) return { settings: {} };
      const { execFile } = await import("node:child_process");
      const { promisify } = await import("node:util");
      try {
        const { stdout } = await promisify(execFile)(join(dir, "bun.exe"), [join(dir, "cli.mjs"), "settings"], { timeout: 30000 });
        return JSON.parse(stdout);
      } catch { return { settings: {} }; }
    } else if (operation === "browse-set") {
      return setBrowseSettings((await browserStatus()).browseDir, request.changes ?? {});
    } else if (operation === "browse-mcp") {
      const bs = await browserStatus();
      const tools = request.tools ?? bs.browseTools;
      if (request.enabled === false) await removeBrowseMcp(directory);
      else await writeBrowseMcp(directory, bs.browseDir, tools);
      new FileSettingsStorage(directory, directory).withLock("global", current => {
        const value = current ? JSON.parse(current) : {};
        value.zepi = { ...value.zepi, browser: { ...value.zepi?.browser, browseTools: tools } };
        return JSON.stringify(value, null, 2) + "\n";
      });
      // Relay caches the tools mode at startup; restart in the background so the UI doesn't block.
      restartBrowseRelay(bs.browseDir).catch(() => {});
      return status();
    } else if (operation === "defaults") {
      const provider = providerId(request.provider);
      const modelRuntime = await runtime();
      const model = modelRuntime.getModel(provider, text(request.model, "Model"));
      if (!model) throw new PiConfigError("The selected model is not in the pi catalog.");
      if (!getSupportedThinkingLevels(model).includes(request.thinking)) throw new PiConfigError("This model does not support the selected thinking level.");
      const manager = settings();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to read pi settings. Configuration was not changed.");
      manager.setDefaultModelAndProvider(provider, model.id);
      manager.setDefaultThinkingLevel(request.thinking);
      await manager.flush();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to save pi settings. Try again.");
      await chmod(join(directory, "settings.json"), 0o600);
    } else if (operation === "key") {
      const provider = providerId(request.provider);
      if (!(await runtime()).getProvider(provider)) throw new PiConfigError("Configure a model for this provider first.");
      const key = text(request.key, "API Key");
      await AuthStorage.create(authPath).modify(provider, async current => ({ type: "api_key", key,
        ...(current?.type === "api_key" && current.env ? { env: current.env } : {}) }));
      await chmod(authPath, 0o600);
    } else if (operation === "remove-key") {
      const provider = providerId(request.provider);
      const stored = (await new ReadOnlyAuthStorage(authPath).list()).some(entry => entry.providerId === provider);
      if (!stored) {
        const inline = (await validateModels(modelsPath)).providers.get(provider)?.apiKey;
        const where = typeof inline === "string" && inline.trim()
          ? (inline.trim().startsWith("$") ? `models.json (${inline.trim()})` : "models.json")
          : "the environment";
        throw new PiConfigError(`No stored credential for ${provider}: it comes from ${where}. Nothing was changed.`);
      }
      await AuthStorage.create(authPath).delete(provider);
    } else if (operation === "list-connection-models") {
      try {
        const provider = providerId(request.provider);
        const endpoint = connectionEndpoint(request.baseUrl, request.api);
        const config = await validateModels(modelsPath);
        const current = config.providers.get(provider);
        const key = request.key?.trim() ? resolveDraftKey(request.key) : undefined;
        if (!sameOrigin(current?.baseUrl, endpoint)) return await fetchConnectionModels(endpoint, request.api, key);
        const modelRuntime = await runtime();
        let auth;
        try { auth = modelRuntime.getProvider(provider) ? await modelRuntime.getAuth(provider, key ? {apiKey:key} : undefined) : undefined; }
        catch { throw new PiConfigError("Unable to resolve connection credentials."); }
        return await fetchConnectionModels(endpoint, request.api, key, auth, auth?.auth.headers ?? current?.headers);
      } catch (error) { throw new PiConfigError(error instanceof PiConfigError || error?.name === 'ConnectionError' ? error.message : "Unable to fetch models. Your draft was not changed."); }
    } else if (operation === "custom-connection") {
      const provider = providerId(request.provider);
      try { connectionEndpoint(request.baseUrl, request.api); }
      catch (error) { throw new PiConfigError(error.message); }
      let ids;
      try { ids = normalizeModelIds(request.models); } catch (error) { throw new PiConfigError(error.message); }
      const key = request.key?.trim() || undefined;
      if (key && (key.length > 8192 || /[\r\n]/.test(key) || key.startsWith('!'))) throw new PiConfigError("Use an API key or a $ENV_VAR reference for this connection.");
      if (key) await new ReadOnlyAuthStorage(authPath).list();
      const config = await validateModels(modelsPath);
      const providers = Object.fromEntries(config.providers);
      const current = providers[provider];
      if ((request.expectedRevision ?? null) !== (current ? connectionRevision(current) : null)) throw new PiConfigError("Connection changed while this page was open. Reload before saving.");
      await guardOrigin(provider, current, request.baseUrl);
      const existing = current?.models ?? [];
      const previous = new Map(existing.filter(isChatModel).map(model => [model.id, model]));
      const specs = request.specs && typeof request.specs === 'object' && !Array.isArray(request.specs) ? request.specs : {};
      providers[provider] = {...current, baseUrl:request.baseUrl.trim(), api:request.api,
        models:[...ids.map(id => previous.get(id) ?? specEntry(id, specs[id]?.name, specs[id])),
          ...existing.filter(model => !isChatModel(model))]};
      const checked = await checkProviders(providers);
      const manager = settings();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to read pi settings. Configuration was not changed.");
      if (manager.getDefaultProvider() === provider && manager.getDefaultModel() && !checked.getModel(manager.getDefaultProvider(), manager.getDefaultModel())) throw new PiConfigError("This would remove the global default model. Choose another default before saving.");
      await atomicJson(modelsPath, {providers});
      if (key) {
        try {
          await AuthStorage.create(authPath).modify(provider, async current => ({type:'api_key', key,
            ...(current?.type === 'api_key' && current.env ? {env:current.env} : {})}));
          await chmod(authPath, 0o600);
        } catch { throw new PiConfigError("Connection saved, but its API key could not be saved. Reload and enter the key again."); }
      }
    } else if (operation === "enabled-models") {
      const manager = settings();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to read pi settings. Configuration was not changed.");
      let patterns;
      if (request.all !== true) {
        if (!Array.isArray(request.enabled) || request.enabled.length > 2000) throw new PiConfigError("Choose the models to enable.");
        const visible = new Set((await status()).providers.flatMap(p => p.models.map(m => `${p.id}/${m.id}`)));
        const refs = [...new Set(request.enabled.map(ref => typeof ref === "string" ? ref.trim() : "").filter(Boolean))];
        if (refs.some(ref => !visible.has(ref))) throw new PiConfigError("The model list changed. Reload the page and try again.");
        patterns = refs;
        const previous = manager.getEnabledModels();
        if (previous?.length) {
          const all = (await runtime()).getModels();
          for (const {model, thinkingLevel} of resolveModelScopeFromModels(previous, all).scopedModels) {
            const ref = `${model.provider}/${model.id}`;
            if (!visible.has(ref)) patterns.push(thinkingLevel ? `${ref}:${thinkingLevel}` : ref);
          }
        } else if (refs.length === visible.size && refs.length > 0) {
          patterns = undefined;
        }
      }
      manager.setEnabledModels(patterns);
      await manager.flush();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to save pi settings. Try again.");
      await chmod(join(directory, "settings.json"), 0o600);
    } else if (operation === "import-connection") {
      let parsed;
      try { parsed = JSON.parse(request.text ?? ""); }
      catch { throw new PiConfigError("Paste a provider JSON object. Nothing was changed."); }
      const incoming = parsed?.providers ?? parsed;
      if (!incoming || typeof incoming !== "object" || Array.isArray(incoming)) throw new PiConfigError("Paste a provider JSON object. Nothing was changed.");
      const names = Object.keys(incoming);
      if (!names.length) throw new PiConfigError("Paste a provider JSON object. Nothing was changed.");
      for (const name of names) providerId(name);
      const config = await validateModels(modelsPath);
      const providers = Object.fromEntries(config.providers);
      for (const name of names) {
        await guardOrigin(name, config.providers.get(name), incoming[name]?.baseUrl);
        providers[name] = incoming[name];
      }
      const checked = await checkProviders(providers);
      const manager = settings();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to read pi settings. Nothing was imported.");
      const defaultProvider = manager.getDefaultProvider();
      const defaultModel = manager.getDefaultModel();
      if (defaultProvider && defaultModel && providers[defaultProvider]
        && !checked.getModel(defaultProvider, defaultModel)) {
        throw new PiConfigError("This import would remove the global default model. Choose another default before importing.");
      }
      await atomicJson(modelsPath, {providers});
    } else if (operation === "remove-connection") {
      const provider = providerId(request.provider);
      const config = await validateModels(modelsPath);
      const providers = Object.fromEntries(config.providers);
      const current = providers[provider];
      if ((request.expectedRevision ?? null) !== (current ? connectionRevision(current) : null)) throw new PiConfigError("Connection changed while this page was open. Reload before saving.");
      const manager = settings();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to read pi settings. Configuration was not changed.");
      if (!current) throw new PiConfigError("Connection not found. Reload before removing it.");
      if (manager.getDefaultProvider() === provider) throw new PiConfigError("This connection provides the global default model. Choose another default before removing it.");
      delete providers[provider];
      await checkProviders(providers);
      try { await AuthStorage.create(authPath).delete(provider); }
      catch { throw new PiConfigError("Could not remove the stored credential. The connection was kept. Check auth.json permissions and retry."); }
      try { await atomicJson(modelsPath, {providers}); }
      catch { throw new PiConfigError("The stored credential was removed, but saving models.json failed. Reload and retry."); }
      const patterns = manager.getEnabledModels();
      if (Array.isArray(patterns)) {
        const kept = patterns.filter(pattern => !pattern.startsWith(`${provider}/`) && pattern !== provider);
        if (kept.length !== patterns.length) {
          manager.setEnabledModels(kept.length ? kept : undefined);
          await manager.flush();
          if (manager.drainErrors().length) throw new PiConfigError("Connection removed, but the model shortlist could not be saved.");
        }
      }
    } else if (operation === "custom-model") {
      const provider = providerId(request.provider);
      const baseUrl = text(request.baseUrl, "Base URL");
      const url = new URL(baseUrl);
      if (!["http:", "https:"].includes(url.protocol) || url.username || url.password) throw new PiConfigError("Enter an HTTP(S) API URL without a username or password.");
      const api = text(request.api, "API Type");
      if (!["openai-completions", "openai-responses", "anthropic-messages"].includes(api)) throw new PiConfigError("Select a supported API type.");
      const id = text(request.model, "Model ID");
      const config = await validateModels(modelsPath);
      const providers = Object.fromEntries(config.providers);
      const current = providers[provider] ?? {};
      await guardOrigin(provider, current, baseUrl);
      const models = [...(current.models ?? [])];
      const index = models.findIndex(model => isChatModel(model) && model.id === id);
      const model = { ...(index >= 0 ? models[index] : {}), id, name: request.name?.trim() || id };
      if (index >= 0) models[index] = model; else models.push(model);
      providers[provider] = { ...current, baseUrl, api, models };
      await checkProviders(providers);
      await atomicJson(modelsPath, {providers});
    } else if (operation === "import") {
      if (resolve(sourceDirectory) === resolve(directory)) throw new PiConfigError("The source is already the Zepi pi configuration directory.");
      if (!(await Promise.all(["models.json", "auth.json", "settings.json"].map(name => access(join(sourceDirectory, name)).then(() => true, () => false)))).some(Boolean)) {
        throw new PiConfigError("Local pi configuration was not found. Nothing was imported.");
      }
      const sourceSettings = SettingsManager.create(sourceDirectory, sourceDirectory, { projectTrusted: false });
      const manager = settings();
      if (sourceSettings.drainErrors().length || manager.drainErrors().length) throw new PiConfigError("Unable to read pi settings. Nothing was imported.");
      const sourceConfig = await validateModels(join(sourceDirectory, "models.json"));
      const sourceAuth = new ReadOnlyAuthStorage(join(sourceDirectory, "auth.json"));
      const credentials = await sourceAuth.list();
      await new ReadOnlyAuthStorage(authPath).list();
      const destination = await validateModels(modelsPath);
      const importedCredentials = [];
      for (const {providerId: id} of credentials) {
        const credential = readStoredCredential(id, join(sourceDirectory, "auth.json"));
        if (!credential) throw new PiConfigError("Could not read the source credential. Nothing was imported.");
        const existing = readStoredCredential(id, authPath);
        if (isDeepStrictEqual(existing, credential)) continue;
        if (!sourceConfig.providers.get(id)?.baseUrl && (destination.providers.get(id)?.baseUrl || existing)) {
          throw new PiConfigError("Cannot verify the server for an imported credential. Resolve the conflicting connection before importing.");
        }
        importedCredentials.push([id, credential]);
      }
      const mergedProviders = Object.fromEntries(destination.providers);
      for (const [id, config] of sourceConfig.providers) {
        const current = mergedProviders[id] ?? {};
        if (config.baseUrl) await guardOrigin(id, current, config.baseUrl);
        const modelKey = model => `${model.type ?? "chat"}:${model.id}`;
        const models = new Map((current.models ?? []).map(model => [modelKey(model), model]));
        for (const model of config.models ?? []) {
          const key = modelKey(model);
          models.set(key, { ...models.get(key), ...model });
        }
        mergedProviders[id] = { ...current, ...config, ...(models.size ? { models: [...models.values()] } : {}) };
      }
      // Validate all input files and the resulting defaults before changing any
      // destination file. The source credential store is strictly read-only.
      const checked = await checkProviders(mergedProviders);
      const provider = sourceSettings.getDefaultProvider();
      const modelId = sourceSettings.getDefaultModel();
      const thinking = sourceSettings.getDefaultThinkingLevel();
      if (provider && modelId) {
        const model = checked.getModel(provider, modelId);
        if (!model) throw new PiConfigError("The local pi default model is missing from the merged catalog. Nothing was imported.");
        if (thinking && !getSupportedThinkingLevels(model).includes(thinking)) throw new PiConfigError("The local default model does not support its thinking level. Nothing was imported.");
      }
      await atomicJson(modelsPath, {providers:mergedProviders});
      const target = AuthStorage.create(authPath);
      for (const [id, credential] of importedCredentials) {
        await target.modify(id, async () => credential);
      }
      if (provider && modelId) manager.setDefaultModelAndProvider(provider, modelId);
      if (thinking) manager.setDefaultThinkingLevel(thinking);
      await manager.flush();
      if (manager.drainErrors().length) throw new PiConfigError("Unable to import default model settings. Try again.");
      for (const name of ["auth.json", "settings.json"]) {
        await chmod(join(directory, name), 0o600).catch(error => { if (error.code !== "ENOENT") throw error; });
      }
    } else if (operation === "check-update") {
      const update = await checkPiUpdate();
      await atomicJson(join(directory, "pi-update.json"), update);
    } else if (operation !== "status") {
      throw new PiConfigError("Unsupported pi settings operation.");
    }
    return status(operation === 'status' && request.refreshModels === true);
  }
  return { execute, status };
}

export async function checkPiUpdate(fetcher = fetch) {
  const checkedAt = new Date().toISOString();
  try {
    const response = await fetcher("https://registry.npmjs.org/@earendil-works%2fpi-coding-agent/latest", {
      signal: AbortSignal.timeout(8000), redirect: "error", headers: { accept: "application/json" },
    });
    if (!response.ok) throw new PiConfigError("registry request failed");
    const data = await response.json();
    const versionPattern = /^(\d+)\.(\d+)\.(\d+)$/;
    if (data.name !== "@earendil-works/pi-coding-agent" || !versionPattern.test(data.version)) throw new PiConfigError("invalid release metadata");
    const a = data.version.split(".").map(Number); const b = bundledVersion.split(".").map(Number);
    const difference = a.map((n, i) => n - b[i]).find(n => n !== 0) ?? 0;
    return { status: difference > 0 ? "update_available" : difference < 0 ? "ahead" : "up_to_date",
      current: bundledVersion, latest: data.version, checkedAt };
  } catch {
    return { status: "error", current: bundledVersion, checkedAt, message: "Unable to reach the update service. Try again later." };
  }
}
