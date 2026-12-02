// End-to-end checks against the local topology (bun tools/ts/local.ts up):
//   bun test scripts/ts/local.test.ts
import * as local from "../../tools/ts/local";
import { suite } from "./suite";

suite("local topology", local);
