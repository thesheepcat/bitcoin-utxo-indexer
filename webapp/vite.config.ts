import { defineConfig, loadEnv } from "vite";
import react from "@vitejs/plugin-react";
import { apiPlugin } from "./server/api.ts";

export default defineConfig(({ mode }) => {
  // Vite only exposes VITE_-prefixed variables to client code, and exposes
  // nothing at all to a plugin's own process. loadEnv reads .env explicitly so
  // the UTXOSET_ variables reach the database config in server/db.ts -- and,
  // because they are not VITE_-prefixed, they never enter the browser bundle.
  const env = loadEnv(mode, process.cwd(), "UTXOSET_");

  return {
    plugins: [react(), apiPlugin(env)],
    server: {
      port: 5173,
      // Reachable from other machines on the LAN, like the database itself.
      host: true,
    },
  };
});
