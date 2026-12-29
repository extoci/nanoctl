// The host sends systematic Reed-Solomon parity (udp_transport.rs).
// Build the multiplication table lazily, only after an actual loss.
let products;
const inverse = new Uint8Array(256);
function tables() {
  products = new Uint8Array(256 * 256);
  const exp = new Uint8Array(510);
  for (let i = 0, x = 1; i < 255; i++) {
    exp[i] = exp[i + 255] = x;
    x <<= 1;
    if (x & 256) x ^= 0x11d;
  }
  for (let i = 0; i < 255; i++) {
    inverse[exp[i]] = exp[255 - i];
    for (let j = 0; j < 255; j++) products[exp[i] * 256 + exp[j]] = exp[i + j];
  }
}

function add(row, offset, bytes, factor) {
  const start = factor * 256;
  for (let i = 0; i < bytes.length; i++) row[offset + i] ^= products[start + bytes[i]];
}

// Solve only for missing parts. A row includes the two little-endian length
// bytes, so a lost short final fragment does not append padding to the decoder.
export function repairFrame(frame) {
  const { parts, parity, parityCount } = frame;
  const count = parts.length - frame.count;
  if (!parity || !count || count > parity.size) return false;
  const missing = [];
  for (let i = 0; i < parts.length; i++) if (!parts[i]) missing.push(i);
  if (!products) tables();
  const rows = [];
  for (const [index, bytes] of parity) {
    const row = new Uint8Array(count + bytes.length);
    row.set(bytes, count);
    let col = 0;
    for (let i = 0; i < parts.length; i++) {
      const factor = inverse[index ^ (parityCount + i)];
      const part = parts[i];
      if (!part) {
        row[col++] = factor;
        continue;
      }
      if (part.length + 2 > bytes.length) return false;
      row[count] ^= products[factor * 256 + (part.length & 255)];
      row[count + 1] ^= products[factor * 256 + (part.length >>> 8)];
      add(row, count + 2, part, factor);
    }
    rows.push(row);
    if (rows.length === count) break;
  }
  // Every square submatrix of the host's Cauchy matrix is nonsingular.
  for (let col = 0; col < count; col++) {
    const pivot = rows[col];
    if (!pivot[col]) return false;
    const scale = 256 * inverse[pivot[col]];
    for (let j = col; j < pivot.length; j++) pivot[j] = products[scale + pivot[j]];
    for (const row of rows) if (row !== pivot) add(row, 0, pivot, row[col]);
  }
  const recovered = [];
  for (const row of rows) {
    const length = row[count] | (row[count + 1] << 8);
    if (!length || length + 2 > row.length - count) return false;
    recovered.push(row.subarray(count + 2, count + 2 + length));
  }
  for (let i = 0; i < count; i++) {
    parts[missing[i]] = recovered[i];
    frame.size += recovered[i].length;
  }
  frame.count = parts.length;
  return true;
}
