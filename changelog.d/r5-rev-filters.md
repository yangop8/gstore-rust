# r5-rev-filters — a review of FILTERs, texts, joins and results

## Changelog

- **A top-k query that is cancelled, or runs out of time, while its best matches are
  looked up in the order of a sum of integers (`ORDER BY ?a + ?b LIMIT 10`, the DP-B
  search) ends with the error for that.** It could panic instead (`index out of
  bounds`; the servers answered 500), if the cancellation came between a value of the
  first variable and those below it. That was so in earlier versions, too.
