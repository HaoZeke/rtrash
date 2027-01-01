// Cloudflare Pages middleware: RFC 9110 Accept: text/markdown negotiation,
// x-markdown-tokens, Content-Signal, RFC 8288 Link headers, and fail-closed
// 404 for unknown /.well-known/* paths with HTTP 304 passthrough.

const CONTENT_SIGNAL = "ai-train=yes, search=yes, ai-input=yes";

const SITE_LINK_HEADER = [
  '</llms.txt>; rel="alternate"; type="text/markdown"',
  '</.well-known/agent-skills/index.json>; rel="service-doc"; type="application/json"',
  '</sitemap.xml>; rel="sitemap"; type="application/xml"',
].join(", ");

function wantsMarkdown(acceptHeader) {
  if (!acceptHeader) return false;
  let mdQ = -1;
  let htmlQ = -1;
  for (const part of acceptHeader.split(",")) {
    const pieces = part.trim().split(";").map((s) => s.trim().toLowerCase());
    const media = pieces[0];
    let q = 1.0;
    for (const param of pieces.slice(1)) {
      if (param.startsWith("q=")) {
        const parsed = Number.parseFloat(param.slice(2));
        if (!Number.isNaN(parsed)) q = parsed;
      }
    }
    if (media === "text/markdown" || media === "text/x-markdown") {
      mdQ = Math.max(mdQ, q);
    } else if (media === "text/html" || media === "application/xhtml+xml") {
      htmlQ = Math.max(htmlQ, q);
    }
  }
  return mdQ > 0 && mdQ >= htmlQ;
}

function appendVaryAccept(headers) {
  const existing = headers.get("Vary");
  if (!existing) {
    headers.set("Vary", "Accept");
  } else if (!existing.toLowerCase().split(",").map((s) => s.trim()).includes("accept")) {
    headers.set("Vary", `${existing}, Accept`);
  }
}

export async function onRequest(context) {
  const { request, env } = context;
  const method = request.method.toUpperCase();
  const url = new URL(request.url);

  if ((method === "GET" || method === "HEAD") && url.pathname.startsWith("/.well-known/")) {
    const assetResp = await env.ASSETS.fetch(request);
    if (assetResp.status === 304) return assetResp;
    const ct = (assetResp.headers.get("Content-Type") || "").toLowerCase();
    if (assetResp.status === 404 || (assetResp.ok && ct.includes("text/html"))) {
      return new Response("Not Found\n", {
        status: 404,
        headers: {
          "Content-Type": "text/plain; charset=utf-8",
          "Cache-Control": "no-store",
          "X-Content-Type-Options": "nosniff",
        },
      });
    }
    return assetResp;
  }

  if ((method === "GET" || method === "HEAD") && wantsMarkdown(request.headers.get("Accept"))) {
    const mdUrl = new URL("/llms.txt", url.origin);
    const assetResp = await env.ASSETS.fetch(new Request(mdUrl.toString(), { method: "GET" }));
    const ct = (assetResp.headers.get("Content-Type") || "").toLowerCase();
    if (assetResp.ok && !ct.includes("text/html")) {
      const body = await assetResp.text();
      const headers = new Headers(assetResp.headers);
      headers.set("Content-Type", "text/markdown; charset=utf-8");
      headers.set("X-Content-Negotiation", "markdown");
      headers.set("x-markdown-tokens", String(Math.max(1, Math.ceil(body.length / 4))));
      headers.set("Content-Signal", CONTENT_SIGNAL);
      headers.set("X-Content-Type-Options", "nosniff");
      headers.set("Access-Control-Allow-Origin", "*");
      headers.set("Cross-Origin-Resource-Policy", "cross-origin");
      headers.set("Link", SITE_LINK_HEADER);
      appendVaryAccept(headers);
      return new Response(method === "HEAD" ? null : body, {
        status: assetResp.status,
        headers,
      });
    }
  }

  const response = await context.next();
  const contentType = (response.headers.get("Content-Type") || "").toLowerCase();
  if (contentType.includes("text/html")) {
    const headers = new Headers(response.headers);
    appendVaryAccept(headers);
    if (!headers.has("Content-Signal")) headers.set("Content-Signal", CONTENT_SIGNAL);
    if (!headers.has("Link")) headers.set("Link", SITE_LINK_HEADER);
    return new Response(response.body, {
      status: response.status,
      statusText: response.statusText,
      headers,
    });
  }
  return response;
}
