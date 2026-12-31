(() => {
    const parse = JSON.parse;
    const stringify = JSON.stringify;
    const pending = new Map();
    const changed = new Map();
    let saved;
    let limit;
    let size = 0;
    let truncated = false;
    let output = [];
    let requests = [];
    let id = 0;
    let done;

    function truncate(value, length) {
        if (value.length <= length) return value;
        const before = value.charCodeAt(length - 1);
        const after = value.charCodeAt(length);
        if (before >= 0xD800 && before <= 0xDBFF && after >= 0xDC00 && after <= 0xDFFF) length--;
        return value.slice(0, length);
    }

    function text(value) {
        const line = typeof value === 'string' ? value : (stringify(value) ?? String(value));
        const remaining = Math.max(0, limit - size);
        const part = truncate(line, remaining);
        if (remaining > 0) output.push(part);
        size += part.length + 1;
        truncated ||= part.length < line.length || remaining === 0;
    }

    function request(kind, args) {
        if (id === 128) throw new Error('Code Mode request limit reached');
        const payload = stringify(args);
        if (payload.length > 131072) throw new Error('Code Mode request is too large');
        const callId = ++id;
        return new Promise((resolve, reject) => {
            pending.set(callId, {resolve, reject});
            requests.push({id: callId, kind, payload});
        });
    }

    const tools = new Proxy(Object.create(null), {
        get(_target, name) {
            if (typeof name === 'string' && name !== 'then') {
                return (args = {}) => request('tool', [name, args]);
            }
        },
    });
    const searchTools = (query, options) => request('search', [query, options]);
    const describeTool = async (name) => (await request('describe', [name])) ?? undefined;
    const describeNamespace = async (name) => (await request('namespace', [name])) ?? undefined;
    const log = (...values) => text(values.map(value => typeof value === 'string' ? value : (stringify(value) ?? String(value))).join(' '));
    const console = Object.freeze({log, info: log, warn: log, error: log, debug: log});

    function store(key, value) {
        if (typeof key !== 'string' || key.length > 1024) throw new Error('Expected a string key of at most 1024 characters');
        const encoded = value === undefined ? undefined : stringify(value);
        if (value !== undefined && encoded === undefined) throw new Error('Expected a JSON value');
        if (encoded?.length > 262144) throw new Error('Store value exceeds 256 KiB');
        changed.set(key, encoded);
    }

    function load(key) {
        const value = changed.has(key) ? changed.get(key) : saved.get(key);
        return value === undefined ? undefined : parse(value);
    }

    async function execute(main, catalog) {
        try {
            const value = await main(tools, catalog, searchTools, describeTool, describeNamespace, text, console, store, load);
            if (value !== undefined) text(value);
            const writes = {set: Object.create(null), delete: []};
            for (const [key, value] of changed) {
                if (value === undefined) writes.delete.push(key);
                else writes.set[key] = parse(value);
            }
            done = {writes};
        } catch (error) {
            done = {error: truncate(String(error), 2048)};
        }
    }

    // The host retains this closure, rather than giving the script a global host callback.
    return (message, main) => {
        if (main) {
            const data = parse(message);
            saved = new Map(Object.entries(data.store).map(([key, value]) => [key, stringify(value)]));
            limit = data.output_bytes;
            void execute(main, data.catalog);
        } else if (message !== undefined) {
            const {id, error, value} = parse(message);
            const call = pending.get(id);
            pending.delete(id);
            if (error === undefined) call.resolve(value);
            else call.reject(new Error(error));
        } else {
            const batch = stringify({requests, output, truncated, done, waiting: pending.size > 0});
            requests = [];
            output = [];
            return batch;
        }
    };
})()
