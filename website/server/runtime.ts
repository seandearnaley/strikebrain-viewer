import { ManagedRuntime } from "effect";
import { FetchHttpClient } from "effect/http";

const runtime = ManagedRuntime.make(FetchHttpClient.layer);
export const run = runtime.runPromise;
