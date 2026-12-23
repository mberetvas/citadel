# Folder Level

How to judge a directory tree. The question throughout: does the tree lead a reader to the right module, and does it keep together what changes together?

## 1. Learn the rules this tree already follows

A path that something else depends on is not a layout choice. Before judging anything, list:

- **Framework and language rules**: directories a framework scans or routes by (`app/`, `pages/`, `migrations/`, `models/`), language rules (Go `internal/` and `cmd/`, the Rust module tree, Python packages, Maven's `src/main/java`), workspace layouts. Look up the convention for the version in use when unsure.
- **Repo rules**: the layout described in the README, agent instructions, architecture docs and ADRs, and the pattern most sibling folders follow.
- **Pinned paths**: folders named in the manifest, build, test and lint config, path aliases, CI filters, Dockerfiles, CODEOWNERS and deploy scripts.

Where these disagree with a generic ideal, they win. A folder that breaks the repo's *own* pattern is a better candidate than a pattern you would have chosen differently.

Work from `git ls-files`, minus generated, vendored and fixture files.

## 2. Check the criteria

Each has a signal to measure. Numbers are starting points for looking, not verdicts; report the measured value.

**Related code lives together.** Signal: *co-change*, files in different folders that keep landing in the same commit. This prints pairs in different folders with at least 5 shared commits, covering at least half of the rarer file's history, ignoring bulk commits and files that no longer exist:

```sh
{ git ls-files --full-name :/; git log --no-merges --name-only --pretty=format:'@' -n 500; } | awk '
  function flush(  i,j,a,b,t){ for(i=1;i<=n;i++) if(n<=20){ c[f[i]]++
      for(j=i+1;j<=n;j++){ a=f[i]; b=f[j]; if(a>b){t=a;a=b;b=t} p[a SUBSEP b]++ } } n=0 }
  /^@$/{flush();log_on=1;next} !log_on{live[$0]=1;next} NF{f[++n]=$0}
  END{ flush(); for(k in p){ split(k,x,SUBSEP); d=x[1]; e=x[2]; sub(/[^\/]*$/,"",d); sub(/[^\/]*$/,"",e)
      m=c[x[1]]<c[x[2]]?c[x[1]]:c[x[2]]
      if(d!=e && (x[1] in live) && (x[2] in live) && p[k]>=5 && p[k]/m>=.5) printf "%d %.0f%% %s | %s\n",p[k],100*p[k]/m,x[1],x[2] } }' | sort -rn | head -30
```

Discount pairs that are expected to move together: code with its test, docs, lockfile or manifest, an entry point that wires everything up, a file and the folder that holds its submodules, and the layers of one feature in a repo organised by layer throughout. If those fill the list, filter them out with `grep -v` before `head` and rerun, before concluding there is no co-change. Co-change often means a leaky seam rather than a wrong folder: [two-levels.md](two-levels.md) decides which.

**Folder edges match module edges.** Signal: what outsiders import from a folder. Count the distinct files inside it that are imported from outside. If the folder has an entry file and callers still reach past it, its interface is missing something or being ignored. A folder of independent modules is meant to be imported file by file: don't add a re-export file just to close it.

**Dependencies run one way.** Signal: list imports between folders as `from → to` with a count, comparing siblings with their subfolders rolled up into them. Look for cycles, and for shared or low-level folders importing from feature or entry folders. Name the exact import lines that close a cycle: two lines are a small fix, forty are a design problem. Work out the graph again without those lines, since cutting one often leaves the cycle in place. Leave out type-only and test-only imports (tests inside a source file too), or count them separately. Where the language has no path imports (autoloading, namespaces, `ref()`), count references to names defined in the folder; if you can't, report the signal as not measured rather than clean.

**Names and depth help a reader find things.** Signals: chains of folders that hold only one folder; folders holding one file while their siblings hold many; a flat folder where several files share a name prefix (`order_*`); one concept under two names, or two concepts under one; a folder name that conflicts with the glossary. Then test it: take three concepts from the glossary or recent commits, predict from the tree alone where each lives, and look. Write the predictions down first, before you measure any other signal and learn the paths. Wrong predictions are the evidence.

**Catch-all folders.** Look at `utils`, `common`, `helpers`, `shared`, `misc`, `lib`, `core`, and any folder whose contents its name does not predict. Signal: for each file in it, which folders import it. A file used by one folder belongs in that folder. A file used by many, with one clear purpose, is fine where it is. Move the misplaced files; the folder itself may stay.

## 3. Keep only what costs something

A candidate needs a measured signal **and** a cost someone actually pays: co-change across folders, wrong predictions, a cycle that blocks a change, a fix that had to be made twice. Co-change can be both, but only for a pair that survives the discounting above. Unusual-looking is not a cost.

Replacing the tree's overall pattern (by layer to by feature, say) is not a loop candidate: done one feature at a time, it can stop halfway with two layouts mixed. If the evidence for it is strong, queue it as a question.

If the history is short or shallow (`git rev-parse --is-shallow-repository`, or under about 30 commits), say so, and rely on imports and predictions alone.

**Leave the layout alone when:**

- a framework, tool or documented decision sets it;
- it is unusual but consistent, and the predictions came out right;
- the area hardly changes, so nobody is paying for it, and the user didn't name it;
- the tree is small enough to take in at a glance, about 15 source files, and no co-change says otherwise;
- the friction sits in a module's interface, so moving the file would leave it as it was;
- the gain is only symmetry, a nicer name, or following another project's layout.

"The layout is sound" is a complete answer. Give the signals you checked and their values.
