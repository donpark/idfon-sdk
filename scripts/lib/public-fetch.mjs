// HTTP GETs for URLs somebody else chose (a caller's episode link, a directory
// listing): public addresses only, so an agent cannot be used to reach this
// machine, its LAN or a cloud metadata service. The check is made on the
// address each connection really uses, on every redirect, so a DNS answer that
// changes between a check and the connection does not get past it.
import { lookup } from "node:dns";
import { createWriteStream } from "node:fs";
import http from "node:http";
import https from "node:https";
import { BlockList, isIP } from "node:net";
import { Transform } from "node:stream";
import { pipeline } from "node:stream/promises";

const NOT_PUBLIC = new BlockList();
for (const range of [
  "0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12",
  "192.0.0.0/24", "192.0.2.0/24", "192.88.99.0/24", "192.168.0.0/16", "198.18.0.0/15",
  "198.51.100.0/24", "203.0.113.0/24", "224.0.0.0/4", "240.0.0.0/4",
  "::/128", "::1/128", "64:ff9b::/96", "64:ff9b:1::/48", "100::/64", "2001::/32", "2001:db8::/32",
  "2002::/16", "fc00::/7", "fe80::/10", "fec0::/10", "ff00::/8",
]) {
  const [net, bits] = range.split("/");
  NOT_PUBLIC.addSubnet(net, Number(bits), net.includes(":") ? "ipv6" : "ipv4");
}

export function isPublicAddress(address) {
  const family = isIP(address);
  return family !== 0 && !NOT_PUBLIC.check(address, family === 6 ? "ipv6" : "ipv4");
}

/// `dns.lookup` for `http.request`: fails if the name has any address that is
/// not public.
function publicLookup(hostname, options, callback) {
  lookup(hostname, { ...options, all: true }, (error, found) => {
    if (error) return callback(error);
    if (!found.length || !found.every(({ address }) => isPublicAddress(address))) {
      return callback(new Error(`${hostname} is not a public address`));
    }
    if (options.all) callback(null, found);
    else callback(null, found[0].address, found[0].family);
  });
}

/// GETs `url`, following up to `redirects` redirects; resolves to the final
/// response, unread.
export function openPublic(url, { headers = {}, signal, redirects = 5 } = {}) {
  return new Promise((resolve, reject) => {
    const target = new URL(url);
    if (!["http:", "https:"].includes(target.protocol)) throw new Error("only http and https URLs can be fetched");
    // A literal address never goes through `lookup`.
    const host = target.hostname.replace(/^\[|\]$/g, "");
    if (isIP(host) && !isPublicAddress(host)) throw new Error(`${host} is not a public address`);
    const request = (target.protocol === "https:" ? https : http).get(
      target,
      { headers, signal, lookup: publicLookup, agent: false },
      (response) => {
        const { statusCode, headers: got } = response;
        if (![301, 302, 303, 307, 308].includes(statusCode) || !got.location) return resolve(response);
        response.destroy();
        if (redirects <= 0) return reject(new Error("too many redirects"));
        try {
          openPublic(new URL(got.location, target), { headers, signal, redirects: redirects - 1 }).then(resolve, reject);
        } catch (error) {
          reject(error);
        }
      },
    );
    request.on("error", reject);
  });
}

/// Saves `url` to `file`, refusing more than `maxBytes`.
export async function downloadPublic(url, file, { maxBytes = 300 * 1024 * 1024, timeoutMs = 600_000 } = {}) {
  const signal = AbortSignal.timeout(timeoutMs);
  const response = await openPublic(url, { headers: { "user-agent": "idfon-radio/1.0" }, signal });
  if (response.statusCode !== 200) {
    response.destroy();
    throw new Error(`HTTP ${response.statusCode}`);
  }
  let size = 0;
  const limit = new Transform({
    transform(chunk, _encoding, done) {
      size += chunk.length;
      done(size > maxBytes ? new Error(`larger than ${maxBytes} bytes`) : null, chunk);
    },
  });
  await pipeline(response, limit, createWriteStream(file, { mode: 0o600 }), { signal });
}
