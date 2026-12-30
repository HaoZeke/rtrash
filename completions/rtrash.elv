# elvish completion for rtrash and its multi-call names
# Preferred install: rtrash setup (into PREFIX/share/elvish/lib)
# Or: rtrash completions elvish > ~/.config/elvish/lib/rtrash.elv
# Then add `use rtrash` to ~/.config/elvish/rc.elv.

use os
use path
use str

var subs = [put empty list status trash-stats du restore undo rm who reap scan kits finder wsl config setup keys completions man]
var opts = [
  &put=[-f --force -i -I --interactive --inspect -r -R --recursive -d --dir -v --verbose --one-file-system --preserve-root --no-preserve-root --trash-dir= --home-only --plain --no-space-check --allow-cross-device --dry-run --in-use= --json --files-from= --files0-from= -0 --zero --help --version]
  &empty=[-n --dry-run -v --verbose -f --force -i --interactive --all-users --plain --all --older-than= --max-size= --max-count= --prune= --until-free= --dangling --refuse-in-use --drm --json --trash-dir= --home-only --help --version]
  &list=[--home-only --trash-dir= --all-users --volumes --trash-dirs --older-than= --newer-than= --larger-than= --smaller-than= --size --show-trashpath --sort= --reverse --last= --depth= --glob= --regex= --name= --cwd-only --directory= --json --format= --help --version]
  &status=[--home-only --trash-dir= --older-than= --newer-than= --larger-than= --smaller-than= --json --check --fix -n --dry-run --help --version]
  &trash-stats=[--top= --home-only --trash-dir= --history --since= --total --measure --space --exit-low --json --help --version]
  &du=[-n --top= -x --one-file-system --include-kernfs -L --follow-symlinks --show-symlink-target --apparent --sort= -C --count --show-mtime --show-relative-size --ratio --bars --graph-style= --tree --tree= --no-unicode --dirs-first --reverse -s --summarize --skip-total --strict --inodes --types --unique --shared --max-depth= --threads= --all-dirs --artefacts --exclude= -X --exclude-from= --filter-from= --files-from= --files0-from= --exclude-caches --type= --exclude-type= --collapse= --exclude-regex= --include-regex= --no-hidden --gitignore --dirs --files --older-than= --newer-than= --min-age= --max-age= --since= --until= --home-only --open-deleted --trash-dir= --no-git --include-dirty --allow-filtered --json --print0 --dupes --trash-dupes --link-dupes --clone-dupes --min-size= -o --output= --devices --ncdu= --ncdu-binary= -f --file= --stacks --pick -i --interactive --no-delete --si --no-prefix --help --version]
  &restore=[-f --force -n --dry-run --overwrite --sort= --conflict= --to= --older-than= --newer-than= --larger-than= --smaller-than= --cwd-only --directory= --plain --no-space-check --newest-first --oldest-first --name= --glob= --regex= -m --match= --latest --all --batch= --json --home-only --trash-dir= --help --version]
  &undo=[-l --list -n --dry-run -f --force --conflict= --json --home-only --trash-dir= --help --version]
  &rm=[--trash-dir= --home-only --older-than= --newer-than= --larger-than= --smaller-than= --batch= --max-count= --refuse-in-use --drm --glob --prefix --substring --regex -m --match= --id= --all-matches -n --dry-run -i --interactive -y --yes -f --force -v --verbose --json --help --version]
  &who=[--json --help --version]
  &reap=[-p --profile= --list-profiles --roots= --depth= --tool --older-than= --age-by= -n --dry-run --permanent --trash --trash-dir= --home-only -v --verbose --shared --install-timer --watch --watch= --remove-timer --timer-status --when-below= --purge-trash --until= --json --help --version]
  &kits=[-n --dry-run --trash --purge --json --depth= --older-than= --whole-entry-age --keep-from= --remote-map= --remote= --target= --sidecar= --hold-marker= --state-dir= --no-cache --time-budget= --trash-dir= --home-only --help --version]
  &scan=[-n --dry-run --trash --xdev --no-xdev --exclude= -0 --zero --json --trash-dir= --home-only --allow-cross-device --help --version]
  &wsl=[--older-than= --all --json --format= --glob= --regex= --name= -m --match= -n --dry-run -f --force --help]
  &finder=[--trash-dir= --all -f --force --conflict= -v --verbose --json --help]
  &config=[--path --default --help --version]
  &setup=[--prefix= --bin-dir= --with-rm --powershell-profile -n --dry-run -f --force -v --verbose --help]
  &keys=[--list -l --sample --path --help]
  &completions=[]
  &man=[]
]
var multi = [&trash=put &trash-put=put &trash-empty=empty &trash-list=list &trash-restore=restore &trash-rm=rm]
var values = [&completions=[bash zsh fish nu powershell elvish] &finder=[put list restore] &wsl=[list restore rm empty]]

# Trashed original paths (path) or names (name), for restore and rm.
fn trashed {|field|
  var fmt = '--format={'$field'}\0'
  try {
    if (has-external rtrash) {
      rtrash list $fmt 2>$os:dev-null | from-terminated "\x00"
    } else {
      trash-list $fmt 2>$os:dev-null | from-terminated "\x00"
    }
  } catch { }
}

# Recycle Bin items by their path under the automount root, for wsl restore and rm.
fn wsl-items {
  try {
    rtrash wsl list '--format={path}\0' 2>$os:dev-null | from-terminated "\x00"
  } catch { }
}

fn complete {|@words|
  var cmd = (path:base $words[0])
  var cur = $words[-1]
  var sub = ''
  if (has-key $multi $cmd) {
    set sub = $multi[$cmd]
  } else {
    for w $words[1..-1] {
      if (has-value $subs $w) {
        set sub = $w
        break
      }
    }
  }
  var cands = []
  if (eq $sub '') {
    # Bare rtrash: a subcommand, or the put options it falls through to.
    if (str:has-prefix $cur -) {
      set cands = [$@opts[put] -h -V]
    } else {
      set cands = $subs
    }
  } elif (and (eq $sub restore) (str:has-prefix $cur --name=)) {
    set cands = [(trashed name | each {|n| put --name=$n })]
  } elif (and (eq $sub wsl) (str:has-prefix $cur --name=)) {
    set cands = [(wsl-items | each {|p| put --name=(path:base $p) })]
  } elif (str:has-prefix $cur -) {
    set cands = $opts[$sub]
  } elif (and (eq $sub wsl) (or (has-value $words[1..-1] restore) (has-value $words[1..-1] rm))) {
    set cands = [(wsl-items)]
  } elif (or (eq $sub restore) (eq $sub rm)) {
    set cands = [(trashed path)]
  } elif (has-key $values $sub) {
    set cands = $values[$sub]
  }
  for c $cands {
    if (str:has-prefix $c $cur) {
      put $c
    }
  }
}

# Register with the line editor (interactive shells only).
# Register with the line editor (interactive shells only).
set edit:completion:arg-completer[rtrash] = $complete~
for name [(keys $multi)] {
  set edit:completion:arg-completer[$name] = $complete~
}
