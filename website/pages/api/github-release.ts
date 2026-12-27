import type { NextApiRequest, NextApiResponse } from "next";

import { run } from "../../server/runtime.ts";
import { releaseWebhook } from "../../server/webhook.ts";

export const config = { api: { bodyParser: false } };

export default async function handler(
  req: NextApiRequest,
  res: NextApiResponse
) {
  res.setHeader("Cache-Control", "no-store");
  if (req.method !== "POST") {
    res.setHeader("Allow", "POST");
    res.status(405).end();
    return;
  }
  const status = await run(
    releaseWebhook(
      req.headers,
      req.iterator({ destroyOnReturn: false }),
      async () => {
        await res.revalidate("/");
      }
    )
  );
  res.status(status).end();
}
