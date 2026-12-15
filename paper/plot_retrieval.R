# Run from the repository root with Rscript --vanilla paper/plot_retrieval.R
results <- "bench_scripts/cram_windows/results/v0.4.0-rc.1"
trials <- read.delim(file.path(results, "timings.tsv"))
trials <- trials[trials$timed == "True", ]
summaries <- read.delim(file.path(results, "retrieval.tsv"))
methods <- c("sfa-representative", "cram-1000")
colors <- c("#005C78", "#A14614")
shapes <- c(21, 24)
rows <- data.frame(
    dataset = rep(c("novaseq", "ont-hg002"), each = 3),
    query = c("name-window1", "name-window128", "ordinal-fastq128",
              "name-window1", "name-window128", "ordinal-fastq32"),
    label = c("1 named window", "128 named windows", "128 full reads",
              "1 named window", "128 named windows", "32 full reads"),
    y = c(6.2, 5.2, 4.2, 2.4, 1.4, 0.4)
)

draw_figure <- function() {
    layout(matrix(c(1, 2, 3, 4, 4, 4), nrow = 2, byrow = TRUE),
           widths = c(1.5, 2.975, 2.975), heights = c(1, 0.12))
    par(cex = 1, family = "sans", fg = "#262626", col.axis = "#404040",
        xaxs = "i", yaxs = "i", las = 1, mgp = c(1.7, 0.35, 0), tcl = -0.18)
    y_limits <- c(0, 7.3)
    par(mar = c(2.5, 0.5, 1.8, 0))
    plot.new()
    plot.window(xlim = c(0, 1), ylim = y_limits)
    text(0, c(7, 3.2), c("NovaSeq", "Nanopore"), adj = 0, font = 2)
    text(0, rows$y, rows$label, adj = 0, cex = 0.9)

    for (cache in c("warm", "cold")) {
        par(mar = c(2.5, 1.1, 1.8, 1.4))
        warm <- cache == "warm"
        ticks <- if (warm) -2:2 else 0:4
        labels <- if (warm) c("0.01", "0.1", "1", "10", "100") else c("1", "10", "100", "1,000", "10,000")
        plot.new()
        plot.window(xlim = range(ticks) + c(-0.06, 0.06), ylim = y_limits)
        title(main = if (warm) "Warm reader" else "Cold open and fetch", cex.main = 1.04)
        abline(v = ticks, col = "#DDDDDD", lwd = 0.65)
        abline(h = 3.65, col = "#BBBBBB", lwd = 0.7)
        axis(1, at = ticks, labels = labels, cex.axis = 0.82, lwd = 0, lwd.ticks = 0.6)
        mtext("Latency (ms, log scale)", side = 1, line = 1.45, cex = 0.82)

        for (i in seq_len(nrow(rows))) {
            for (j in seq_along(methods)) {
                cell <- function(data) {
                    data$dataset == rows$dataset[i] & data$query == rows$query[i] &
                        data$cache == cache & data$key == methods[j]
                }
                ms <- trials$elapsed_ms[cell(trials)]
                reported <- summaries[cell(summaries), ]
                stopifnot(nrow(reported) == 1, length(ms) == reported$trials,
                          isTRUE(all.equal(median(ms), reported$median_ms)),
                          all(log10(ms) >= min(ticks) & log10(ms) <= max(ticks)))
                y <- rows$y[i] + c(0.16, -0.16)[j]
                # Slight vertical offsets expose overlapping trials without moving their latencies.
                points(log10(ms), y + seq(-0.11, -0.035, length.out = length(ms)),
                       pch = 16, cex = 0.51, col = adjustcolor(colors[j], alpha.f = 0.58))
                points(log10(median(ms)), y + 0.05, pch = shapes[j], cex = 1.04,
                       bg = colors[j], col = "white", lwd = 0.65)
            }
        }
    }

    par(mar = rep(0, 4))
    plot.new()
    legend("center", horiz = TRUE, bty = "n", cex = 0.92,
           legend = c("SFASTA median", "uCRAM median", "Individual trial"),
           pch = c(shapes, 16), pt.bg = c(colors, NA), col = c(colors, "#888888"),
           pt.cex = c(1.04, 1.04, 0.55))
}

output <- "paper/figures"
dir.create(output, showWarnings = FALSE)
cairo_pdf(file.path(output, "retrieval.pdf"), width = 7.45, height = 3.75, pointsize = 10)
draw_figure()
invisible(dev.off())
png(file.path(output, "retrieval.png"), width = 7.45, height = 3.75,
    units = "in", res = 220, pointsize = 10, type = "cairo")
draw_figure()
invisible(dev.off())
