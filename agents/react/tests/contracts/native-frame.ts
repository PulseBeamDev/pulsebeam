// The installed Python publisher tags every fragment with the record sequence.
export function checkNativeFrame(data: Uint8Array, sequence: bigint) {
  const length = sequence % 30n === 0n ? 65_536 : 11 + 2048;
  if (
    data.length !== length ||
    data[0] !== 0 ||
    data[1] !== 255 ||
    data[2] !== 128
  )
    throw new Error("Incomplete native frame event");
  const timestamp = new DataView(
    data.buffer,
    data.byteOffset,
    data.byteLength,
  ).getBigInt64(3, true);
  if (timestamp !== -9007199254740993n + sequence)
    throw new Error("Native frame event lost the application timestamp");
  const tag = Number(sequence & 255n);
  for (let i = 0; i < length - 11; i++) {
    if (data[11 + i] !== ((i ^ (i >> 8) ^ tag) & 255))
      throw new Error(
        `Native frame event ${sequence} changed at byte ${11 + i}`,
      );
  }
}
