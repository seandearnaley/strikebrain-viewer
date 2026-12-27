import { downloadVersion } from "../server/release.ts";
import { run } from "../server/runtime.ts";
import { Home } from "./home.tsx";

export const metadata = { alternates: { canonical: "/" } };
export const revalidate = 3600;

export default async function Page() {
  const version = await run(downloadVersion);
  return <Home version={version} />;
}
