package main

import (
	"compress/gzip"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
)

// Both plain files and compressed outputs preserve the capture durability
// boundary. A successful gzip close alone does not certify collector:end.
type syncWriter interface {
	io.Writer
	Sync() error
}

type syncWriteCloser interface {
	syncWriter
	io.Closer
}

type captureOutput struct {
	file       syncWriteCloser
	compressor *gzip.Writer
	closed     bool
	closeErr   error
}

func newCaptureOutput(file syncWriteCloser, compressed bool) (*captureOutput, error) {
	out := &captureOutput{file: file}
	if compressed {
		var err error
		out.compressor, err = gzip.NewWriterLevel(file, gzip.BestSpeed)
		if err != nil {
			return nil, errors.Join(err, file.Close())
		}
	}
	return out, nil
}

func openCaptureOutput(path string, compressed bool) (*captureOutput, error) {
	file, err := os.OpenFile(path, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return nil, err
	}
	return newCaptureOutput(file, compressed)
}

func (out *captureOutput) Write(data []byte) (int, error) {
	if out.closed {
		return 0, os.ErrClosed
	}
	if out.compressor != nil {
		return out.compressor.Write(data)
	}
	return out.file.Write(data)
}

func (out *captureOutput) Sync() error {
	if out.closed {
		return os.ErrClosed
	}
	if out.compressor != nil {
		if err := out.compressor.Flush(); err != nil {
			return err
		}
	}
	return out.file.Sync()
}

func (out *captureOutput) Close() error {
	if out.closed {
		return out.closeErr
	}
	out.closed = true
	var finalErr error
	if out.compressor != nil {
		finalErr = out.compressor.Close()
	}
	// Sync again after the gzip footer, then close even on flush/sync failure.
	out.closeErr = errors.Join(finalErr, out.file.Sync(), out.file.Close())
	return out.closeErr
}

// segmentPath derives `<stem>.segNNNN<ext>` from basePath so rotating captures
// preserve standard `.ndjson.gz` / `.ndjson` suffixes for downstream sealers.
func segmentPath(basePath string, index int) string {
	switch {
	case strings.HasSuffix(basePath, ".ndjson.gz"):
		return fmt.Sprintf("%s.seg%04d.ndjson.gz", strings.TrimSuffix(basePath, ".ndjson.gz"), index)
	case strings.HasSuffix(basePath, ".ndjson"):
		return fmt.Sprintf("%s.seg%04d.ndjson", strings.TrimSuffix(basePath, ".ndjson"), index)
	case strings.HasSuffix(basePath, ".gz"):
		return fmt.Sprintf("%s.seg%04d.gz", strings.TrimSuffix(basePath, ".gz"), index)
	default:
		return fmt.Sprintf("%s.seg%04d", basePath, index)
	}
}

type sealJob struct {
	active  *captureOutput
	partial string
	final   string
}

// rollingCaptureOutput publishes the closed and synced contents of each
// active .partial under a new final name. Rotated segments are closed, fsynced,
// and hard-linked by a dedicated background sealer goroutine so the capture
// consumer loop never stalls on multi-fsync rotation latency.
type rollingCaptureOutput struct {
	basePath    string
	compressed  bool
	index       int
	active      *captureOutput
	partialPath string
	finalPath   string
	sealedPaths []string

	sealCh    chan sealJob
	doneCh    chan struct{}
	closeOnce sync.Once
	mu        sync.Mutex
	sealErr   error
}

func openRollingCaptureOutput(basePath string, compressed bool) (*rollingCaptureOutput, error) {
	r := &rollingCaptureOutput{
		basePath:   basePath,
		compressed: compressed,
		sealCh:     make(chan sealJob, 2),
		doneCh:     make(chan struct{}),
	}
	go r.runSealer()
	if err := r.openSegment(0); err != nil {
		r.stopSealer()
		return nil, err
	}
	return r, nil
}

func (r *rollingCaptureOutput) runSealer() {
	defer close(r.doneCh)
	for job := range r.sealCh {
		if err := sealSegmentJob(job); err != nil {
			r.mu.Lock()
			if r.sealErr == nil {
				r.sealErr = err
			}
			r.mu.Unlock()
			continue
		}
		r.mu.Lock()
		r.sealedPaths = append(r.sealedPaths, job.final)
		r.mu.Unlock()
	}
}

func sealSegmentJob(job sealJob) error {
	if err := job.active.Close(); err != nil {
		return err
	}
	dir, err := os.Open(filepath.Dir(job.final))
	if err != nil {
		return err
	}
	return errors.Join(publishSegment(job.partial, job.final, dir.Sync), dir.Close())
}

func (r *rollingCaptureOutput) backgroundErr() error {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.sealErr
}

func (r *rollingCaptureOutput) stopSealer() {
	r.closeOnce.Do(func() {
		close(r.sealCh)
	})
	<-r.doneCh
}

func (r *rollingCaptureOutput) openSegment(index int) error {
	final := segmentPath(r.basePath, index)
	partial := final + ".partial"
	if _, err := os.Lstat(final); err == nil {
		return fmt.Errorf("segment output already exists: %s", final)
	} else if !errors.Is(err, os.ErrNotExist) {
		return err
	}
	out, err := openCaptureOutput(partial, r.compressed)
	if err != nil {
		return err
	}
	r.index = index
	r.active = out
	r.partialPath = partial
	r.finalPath = final
	return nil
}

func (r *rollingCaptureOutput) Write(data []byte) (int, error) {
	if r.active == nil {
		return 0, os.ErrClosed
	}
	return r.active.Write(data)
}

func (r *rollingCaptureOutput) Sync() error {
	if r.active == nil {
		return os.ErrClosed
	}
	return r.active.Sync()
}

func (r *rollingCaptureOutput) sealCurrent() (string, error) {
	if r.active == nil {
		r.stopSealer()
		if err := r.backgroundErr(); err != nil {
			return "", err
		}
		return "", os.ErrClosed
	}
	job := sealJob{
		active:  r.active,
		partial: r.partialPath,
		final:   r.finalPath,
	}
	r.active = nil
	r.sealCh <- job
	r.stopSealer()
	if err := r.backgroundErr(); err != nil {
		return "", err
	}
	return job.final, nil
}

func publishSegment(partial, final string, syncDir func() error) error {
	// Link makes the complete file visible atomically and fails if another
	// writer created final while this segment was recording.
	if err := os.Link(partial, final); err != nil {
		return err
	}
	if err := syncDir(); err != nil {
		return fmt.Errorf("sync published segment %s: %w", final, err)
	}
	if err := os.Remove(partial); err != nil {
		return err
	}
	if err := syncDir(); err != nil {
		return fmt.Errorf("sync removal of %s: %w", partial, err)
	}
	return nil
}

// Rotate opens segment `index+1` immediately and hands the previous `.partial`
// segment to the background sealer so multi-fsync publication never blocks WS reads.
func (r *rollingCaptureOutput) Rotate() (string, int, error) {
	if err := r.backgroundErr(); err != nil {
		return "", r.index, err
	}
	if r.active == nil {
		return "", r.index, os.ErrClosed
	}
	prevJob := sealJob{
		active:  r.active,
		partial: r.partialPath,
		final:   r.finalPath,
	}
	r.active = nil
	nextIdx := r.index + 1
	if err := r.openSegment(nextIdx); err != nil {
		r.sealCh <- prevJob
		r.stopSealer()
		return prevJob.final, r.index, errors.Join(err, r.backgroundErr())
	}
	r.sealCh <- prevJob
	return filepath.Base(prevJob.final), nextIdx, nil
}

// Abort closes any unsealed `.partial` file on error without renaming it and
// waits for previously rotated segments to finish background sealing cleanly.
func (r *rollingCaptureOutput) Abort() error {
	var closeErr error
	if r.active != nil {
		active := r.active
		r.active = nil
		closeErr = active.Close()
	}
	r.stopSealer()
	return errors.Join(closeErr, r.backgroundErr())
}
