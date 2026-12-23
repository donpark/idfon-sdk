import { webSearch } from "eve/tools/web_search";

// Eve's default search, kept with the default tools off: it runs at the model
// gateway and reaches nothing on this host.
export default webSearch({ provider: "parallel" });
