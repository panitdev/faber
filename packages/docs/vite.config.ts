import { defineConfig } from "vite";
import tailwindcss from "@tailwindcss/vite";
import press from "fumapress/vite";
import { fumadocsMdx } from "fumadocs-mdx/vite";

// Served by faber-ui's server.ts under /docs, from the same image as the app.
export default defineConfig({
  plugins: [press({ basePath: "/docs/" }), fumadocsMdx(), tailwindcss()],
});
