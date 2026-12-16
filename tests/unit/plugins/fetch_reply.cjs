// Runs a wrapped plugin whose `plugin.fetch` requests are answered from a table of replies by url,
// and prints what the plugin hands to `__report`.
// usage: bun fetch_reply.cjs <plugin.js> <replies.json> <plugin_loads.js>
const fs = require('node:fs');

const [, , pluginPath, repliesPath, registryPath] = process.argv;
const replies = JSON.parse(fs.readFileSync(repliesPath, 'utf8'));

globalThis.window = globalThis;
globalThis.__report = (seen) => console.log(JSON.stringify(seen));
globalThis.cefQuery = ({ request, onSuccess }) => {
    const { channel, args } = JSON.parse(request);
    if (channel === 'plugin.fetch') onSuccess(JSON.stringify(replies[args[1]]));
};
const run = (path) => (0, eval)(fs.readFileSync(path, 'utf8'));
run(registryPath);
run(pluginPath);
