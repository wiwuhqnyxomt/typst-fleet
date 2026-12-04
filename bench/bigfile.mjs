// A project file past one answer slot (4 MiB), and a document that reads
// it back and checks it at the chunk seams. Such a file used to run past
// the slot: the acceptor died and the compile never answered.
//
// The bench server serves the file on demand as `/big/<bytes>` (byte k
// holds k mod 251) and the fleet's binder fetches project files by their
// path, so the browser and headless smoke tests compile BIG_FILE_DOC as
// is; the editor-path bench names a file of its own.

export const BIG_FILE_SIZE = 5 * 1024 * 1024 + 123;
export const BIG_FILE_PATH = `big/${BIG_FILE_SIZE}`;

/** One answer slot: the bytes on either side of that seam are checked. */
const SLOT = 4 * 1024 * 1024;

export function bigFileDoc(path) {
  const spots = [0, SLOT - 1, SLOT, SLOT + 1, BIG_FILE_SIZE - 1];
  return `#let bytes = read("${path}", encoding: none)
#assert(bytes.len() == ${BIG_FILE_SIZE}, message: "length " + str(bytes.len()))
#for k in (${spots.join(", ")}) {
  assert(bytes.at(k) == calc.rem(k, 251), message: "byte " + str(k))
}
= Read whole

A file past the slot size, checked at the seams.
`;
}

export const BIG_FILE_DOC = bigFileDoc(BIG_FILE_PATH);
