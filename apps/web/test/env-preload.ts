// Test preload (see bunfig.toml): give the web env the one variable it
// requires, before any test file loads. Several node components reach the
// tRPC client, which validates the env when it loads; without this, whichever
// test file reaches it first throws, and the half-loaded env module then
// breaks every later file that imports it.
process.env.VITE_SERVER_URL ??= "http://localhost:3000";
