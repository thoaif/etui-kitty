# Fill shared memory objects with write(2), not mmap

`Shm::put` fills each tile's shared memory object with `write(2)`. Writing through an
`mmap` of the object would raise SIGBUS when `/dev/shm` is full. `write(2)` returns ENOSPC
instead, and the renderer then unlinks the object and sends the tile with the `direct`
transport.
