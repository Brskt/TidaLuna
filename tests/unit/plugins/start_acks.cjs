// Runs a wrapped plugin after the plugins loaded before it, and prints the raw ack requests sent
// once its top level settled, one per line: the host's parser judges them, not JSON.parse here.
// usage: bun start_acks.cjs <plugin.js> <plugin_loads.js> [<earlier plugin.js>...]
const fs = require('node:fs');

// Taken before any plugin runs: they may replace every global these name.
const call = Function.prototype.call;
const join = call.bind(Array.prototype.join);
const indexOf = call.bind(String.prototype.indexOf);
const wait = globalThis.setTimeout;
const out = process.stdout;
// Sets up Bun's lazy stream before any patch.
out.write('');
const [, , pluginPath, registryPath, ...earlierPaths] = process.argv;
const requests = [];

globalThis.window = globalThis;
globalThis.self = globalThis;
globalThis.cefQuery = ({ request }) => {
    if (indexOf(request, '"channel":"jsrt.') >= 0) requests[requests.length] = request;
};
const run = (src) => (0, eval)(src);
// In one function scope, as the page's preload runs it: its variables are not globals.
run('(function(){\n' + fs.readFileSync(registryPath, 'utf8') + '\n})();');
for (const path of earlierPaths) run(fs.readFileSync(path, 'utf8'));
run(fs.readFileSync(pluginPath, 'utf8'));
wait(() => out.write(join(requests, '\n')), 50);
