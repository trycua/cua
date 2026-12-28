package events

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"runtime"
	"sync"
)

// File appends to path and keeps it within max bytes: when a line would
// pass it, the file moves to path.1 (replacing the previous one) and a new
// one starts. The two never hold more than 2*max bytes: when the file
// cannot move, it is emptied instead, and a line that still does not fit is
// dropped. Both are the owner's only (0600).
type File struct {
	mu   sync.Mutex
	path string
	max  int64
	f    *os.File // nil: closed, or not reopened after a rotation
	size int64
	done bool
}

// OpenFile opens path for appending.
func OpenFile(path string, max int64) (*File, error) {
	w := &File{path: path, max: max}
	// What an earlier gateway left is held to the same bounds.
	old := path + ".1"
	if st, err := os.Lstat(old); err == nil {
		if st.Size() > max {
			err = os.Remove(old)
		} else if st.Mode().IsRegular() {
			err = os.Chmod(old, 0o600)
		}
		if err != nil {
			return nil, err
		}
	} else if !errors.Is(err, fs.ErrNotExist) {
		return nil, err
	}
	if err := w.open(); err != nil {
		return nil, err
	}
	return w, nil
}

func (w *File) open() error {
	f, err := os.OpenFile(w.path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	st, err := f.Stat()
	// Windows has no owner-only mode: the folder's ACL applies.
	if err == nil && runtime.GOOS != "windows" && st.Mode().Perm() != 0o600 {
		err = f.Chmod(0o600)
	}
	if err != nil {
		f.Close()
		return err
	}
	w.f, w.size = f, st.Size()
	return nil
}

// rotate starts a new file.
func (w *File) rotate() error {
	w.f.Close()
	w.f = nil
	// A file already over max (an earlier gateway's) is not worth keeping.
	if w.size > w.max || os.Rename(w.path, w.path+".1") != nil {
		if err := os.Truncate(w.path, 0); err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
	}
	return w.open()
}

// Write appends the line p.
func (w *File) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.done {
		return 0, os.ErrClosed
	}
	n := int64(len(p))
	if n > w.max {
		return 0, fmt.Errorf("a line of %d bytes, at most %d", n, w.max)
	}
	if w.f == nil {
		if err := w.open(); err != nil {
			return 0, err
		}
	}
	if w.size+n > w.max {
		if err := w.rotate(); err != nil {
			return 0, err
		}
	}
	written, err := w.f.Write(p)
	w.size += int64(written)
	return written, err
}

// Close closes the file.
func (w *File) Close() error {
	w.mu.Lock()
	defer w.mu.Unlock()
	w.done = true
	if w.f == nil {
		return nil
	}
	err := w.f.Close()
	w.f = nil
	return err
}
