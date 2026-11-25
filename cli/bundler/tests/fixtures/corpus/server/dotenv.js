// CJS package that requires fs/path/os/crypto at the top level; parse() never touches them.
import dotenv from "dotenv";
export default (req, ctx) => ctx.json(dotenv.parse("A=1\nB='two words'\n# c\nC=\"x\\ny\""));
