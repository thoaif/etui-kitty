# Keep the rasteriser's primitive cache off

`Raster` creates the `hdrshot-egui-backend` renderer with `with_caching(false)`. The
primitive cache is slower for the few large primitives that egui produces, and its tile
re-compositing can leave stale pixels when windows reorder.
