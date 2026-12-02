// End-to-end checks against the Lima topology (the steps of tools/ts/lima.ts):
//   bun test scripts/ts/lima.test.ts
import * as lima from "../../tools/ts/lima";
import { suite } from "./suite";

suite("lima topology", lima);
