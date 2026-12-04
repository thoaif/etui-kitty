# Use threads only from 16 tiles

`par::chunks` runs a job on the calling thread when it has fewer than 16 tiles
(`MIN_PARALLEL`), because below that starting the threads costs more than they save.
Measured at 4K with 4 threads, hashing gained from threads from about 16 tiles on, and
writing tiles from about 4. `chunks` uses the one threshold for both jobs.
