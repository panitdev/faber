"use client";
import { createOpenAPIPage } from "fumadocs-openapi/ui";

// No playground: the site is static, and the external API is called from an
// app's server, so a request sent from this page would not get through.
export const OpenAPIPage = createOpenAPIPage({
  playground: { enabled: false },
});
