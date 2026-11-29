import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import path from "node:path";

export default defineConfig({
  plugins: [react()],
  define: { "process.env.NODE_ENV": JSON.stringify("production") },
  resolve: { alias: { "@": path.resolve(import.meta.dirname, "src") } },
  build: {
    target: "es2022",
    cssMinify: false,
    outDir: "dist/desktop",
    emptyOutDir: true,
    lib: {
      entry: path.resolve(import.meta.dirname, "src/app/desktop/tooltip-controls.tsx"),
      name: "PipingDesktopControls",
      formats: ["iife"],
      fileName: () => "desktop-controls.js",
      cssFileName: "desktop-controls",
    },
  },
});
