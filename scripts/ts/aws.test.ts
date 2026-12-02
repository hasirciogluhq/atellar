// End-to-end checks against the AWS topology (tofu -chdir=tools/tofu/aws apply):
//   bun test scripts/ts/aws.test.ts
import * as aws from "../../tools/ts/aws";
import { suite } from "./suite";

suite("aws topology", aws);
