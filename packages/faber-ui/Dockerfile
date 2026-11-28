FROM oven/bun:1 AS builder
WORKDIR /app
COPY packages/faber-ui/package.json packages/faber-ui/bun.lock ./
RUN bun install --frozen-lockfile
COPY packages/faber-ui/ ./
ENV NODE_ENV=production
RUN bun run build

# The user-facing docs (packages/docs) are a static Fumapress site built with
# basePath /docs/; server.ts serves them from dist/docs in this same image.
FROM oven/bun:1 AS docs
WORKDIR /docs
COPY packages/docs/package.json packages/docs/bun.lock ./
RUN bun install --frozen-lockfile
COPY packages/docs/ ./
ENV NODE_ENV=production
RUN bun run build

FROM oven/bun:1-slim AS runner
WORKDIR /app
ENV NODE_ENV=production PORT=3000 HOST=0.0.0.0
COPY --from=builder --chown=bun:bun /app/dist ./dist
COPY --from=docs --chown=bun:bun /docs/dist/public ./dist/docs
COPY --from=builder --chown=bun:bun /app/server.ts ./server.ts
USER bun
EXPOSE 3000
CMD ["bun", "server.ts"]
