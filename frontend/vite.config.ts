import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  server: {
    proxy: {
      // The string shorthand would rewrite Host, and drift refuses requests whose
      // Origin and Host differ.
      "/api": {
        target: "http://localhost:8000",
        changeOrigin: false,
      },
      "/ws": {
        target: "ws://localhost:8000",
        ws: true,
      },
    },
  },
});
