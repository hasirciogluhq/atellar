// End-to-end checks against the AWS topology (tofu apply, then bun tools/ts/aws.ts setup and deploy):
//   bun test scripts/ts/aws.test.ts
import * as aws from "../../tools/ts/aws";
import { suite } from "./suite";

suite("aws topology", aws);
