import logging
import os
import subprocess
from typing import Dict
from xml.etree import ElementTree

import acoustid
import cv2
import imagehash
import librosa
import numpy as np
from fastdtw import fastdtw
from PIL import Image
from scipy.spatial.distance import cosine
from skimage.metrics import structural_similarity as ssim

# import requests


logger = logging.getLogger("desktopenv.metrics.vlc")


def is_vlc_playing(actual_status_path: str, rule: Dict[str, str]) -> float:
    """
    Checks if VLC is currently playing a file.
    """
    with open(actual_status_path, "rb") as file:
        actual_status = file.read().decode("utf-8")

    tree = ElementTree.fromstring(actual_status)
    status = tree.find("state").text
    if status == "playing":
        if rule["type"] == "file_name":
            file_info = tree.find('information/category[@name="meta"]/info[@name="filename"]').text
            if file_info:
                return 1 if file_info.endswith(rule["file_name"]) else 0
        elif rule["type"] == "url":
            file_info = tree.find('information/category[@name="meta"]/info[@name="url"]').text
            if file_info:
                return 1 if file_info.endswith(rule["url"]) else 0
        else:
            logger.error(f"Unknown type: {rule['type']}")
            return 0
    else:
        return 0


def _vlc_setting(config_path: str, name: str, default: str) -> str:
    """The value VLC uses for ``name``: a commented line only documents a default."""
    value = default
    with open(config_path, "rb") as file:
        config = file.read().decode("utf-8", errors="replace")
    for line in config.splitlines():
        key, separator, text = line.strip().partition("=")
        if separator and key == name:
            value = text.strip()
    return value


# fixme: part of this function can be moved to getters
def is_vlc_recordings_folder(actual_config_path: str, rule: Dict[str, str]) -> float:
    """
    Checks if VLC's recording folder is set to the expected value.
    """
    folder = _vlc_setting(actual_config_path, "input-record-path", "")
    return float(folder == rule["recording_file_path"])


def is_vlc_fullscreen(actual_window_size, screen_size):
    if (
        actual_window_size["width"] == screen_size["width"]
        and actual_window_size["height"] == screen_size["height"]
    ):
        return 1
    else:
        return 0


def compare_images(image1_path, image2_path):
    # You would call this function with the paths to the two images you want to compare:
    # score = compare_images('path_to_image1', 'path_to_image2')
    # print("Similarity score:", score)

    if not image1_path or not image2_path:
        return 0

    # Open the images and convert to grayscale
    image2 = Image.open(image2_path).convert("L")
    try:
        image1 = Image.open(image1_path).convert("L")
    except (OSError, SyntaxError, ValueError, Image.DecompressionBombError) as e:
        logger.info("The file is not an image: %s", e)
        return 0

    # Resize images to the smaller one's size for comparison
    image1_size = image1.size
    image2_size = image2.size
    new_size = min(image1_size, image2_size)
    if min(new_size) < 7:  # the window of SSIM
        return 0

    image1 = image1.resize(new_size, Image.Resampling.LANCZOS)
    image2 = image2.resize(new_size, Image.Resampling.LANCZOS)

    # Convert images to numpy arrays
    image1_array = np.array(image1)
    image2_array = np.array(image2)

    # Calculate SSIM between two images
    similarity_index = ssim(image1_array, image2_array)

    return max(0.0, similarity_index)  # SSIM is negative for inverted images


def compare_audios(audio_path_1, audio_path_2):
    """
    Compare two audio files and return a similarity score in the range [0, 1].
    audio_path_1, audio_path_2: paths to the audio files to compare
    """
    # Example Usage:
    # similarity = compare_audios_simple('path_to_audio1.mp3', 'path_to_audio2.mp3')
    # print(f'Similarity Score: {similarity}')

    # Convert to common format if necessary and load audio
    if not audio_path_1 or not audio_path_2:
        return 0

    # Load the audio files and extract MFCC features
    y2, sr2 = librosa.load(audio_path_2)
    mfcc2 = librosa.feature.mfcc(y=y2, sr=sr2)

    try:
        y1, sr1 = librosa.load(audio_path_1)
    except Exception as e:  # each audio backend has its own errors
        logger.info("The file is not audio: %s", e)
        return 0
    mfcc1 = librosa.feature.mfcc(y=y1, sr=sr1)

    # Normalize the MFCC features
    mfcc1 = librosa.util.normalize(mfcc1, axis=1)
    mfcc2 = librosa.util.normalize(mfcc2, axis=1)

    # Define a lambda function to compute cosine distance
    def dist_func(x, y):
        return cosine(x, y)

    # Use the DTW algorithm to find the best alignment path
    distance, path = fastdtw(mfcc1.T, mfcc2.T, dist=dist_func)

    # Calculate the similarity score, here we use 1/(1+distance) to convert distance to a similarity score
    similarity = 1 / (1 + distance)

    return similarity


def compare_audios_by_dl_model(audio_path_1, audio_path_2):
    pass


def compare_videos(video_path1, video_path2, max_frames_to_check=100, threshold=5):
    # Open both video files
    cap1 = cv2.VideoCapture(video_path1)
    cap2 = cv2.VideoCapture(video_path2)

    frames_checked = 0
    mismatch_count = 0

    while frames_checked < max_frames_to_check:
        # Read frames from both videos
        ret1, frame1 = cap1.read()
        ret2, frame2 = cap2.read()

        if not ret2 and frames_checked == 0:
            raise ValueError(f"the reference video {video_path2} has no readable frame")

        # If a video ends, then check if both ended to confirm they are of the same length
        if not ret1 or not ret2:
            return ret1 == ret2

        # Convert frames to PIL Images
        frame1 = Image.fromarray(cv2.cvtColor(frame1, cv2.COLOR_BGR2RGB))
        frame2 = Image.fromarray(cv2.cvtColor(frame2, cv2.COLOR_BGR2RGB))

        # Compute the perceptual hash for each frame
        hash1 = imagehash.phash(frame1)
        hash2 = imagehash.phash(frame2)

        # Increment the frames checked
        frames_checked += 1

        # Compute the difference in the hashes
        if hash1 - hash2 > threshold:
            mismatch_count += 1
            # If there's a significant difference, the frames are not the same
            if mismatch_count > threshold:
                return False

    # If we reach here, the content appears to be the same
    return True


def are_audio_files_similar(mp3_file_path, mp4_file_path):
    # Extract audio fingerprint from MP3 file
    mp3_fingerprint, mp3_duration = acoustid.fingerprint_file(mp3_file_path)

    # Extract the audio stream from the MP4 file
    mp4_audio_path = os.path.splitext(mp4_file_path)[0] + "_extracted.mp3"
    try:
        subprocess.run(
            [
                "ffmpeg",
                "-i",
                mp4_file_path,
                "-vn",
                "-ar",
                "44100",
                "-ac",
                "2",
                "-ab",
                "192k",
                "-f",
                "mp3",
                mp4_audio_path,
            ],
            check=True,
        )
    except subprocess.CalledProcessError as e:
        print(f"An error occurred during audio extraction from MP4: {e}")
        return False

    # Extract audio fingerprint from the extracted audio
    mp4_fingerprint, mp4_duration = acoustid.fingerprint_file(mp4_audio_path)

    # Clean up temporary extracted audio file
    os.remove(mp4_audio_path)

    # Compare fingerprints (rudimentary comparison)
    if mp3_duration >= mp4_duration and mp3_fingerprint == mp4_fingerprint:
        return True

    return False


def check_qt_bgcone(actual_config_path, rule):
    value = _vlc_setting(actual_config_path, "qt-bgcone", "1")
    return float(value == str(rule["expected_qt_bgcone"]))


def check_qt_max_volume(actual_config_path, rule):
    value = _vlc_setting(actual_config_path, "qt-max-volume", "125")
    return float(value == str(rule["expected_qt_max_volume"]))


def check_qt_minimal_view(actual_config_path, rule):
    value = _vlc_setting(actual_config_path, "qt-minimal-view", "0")
    return float(value == str(rule["expected_qt_minimal_view"]))


def check_qt_video_resize(actual_config_path, rule):
    value = _vlc_setting(actual_config_path, "qt-video-autoresize", "1")
    return float(value == str(rule["qt-video-autoresize"]))


def check_qt_slider_colours(actual_config_path, rule):
    colours = _vlc_setting(
        actual_config_path, "qt-slider-colours", "153;210;153;20;210;20;255;199;15;245;39;29"
    )
    if rule["type"] == "match":
        return float(colours == rule["expected_qt_slider_colours"])
    if rule["type"] == "blackish":
        try:
            values = [int(value) for value in colours.split(";")]
        except ValueError:
            return 0.0
        # Four RGB colours, all dark
        return float(len(values) == 12 and max(values) < 100)
    raise ValueError(f"unknown rule type {rule['type']!r}")


def check_global_key_play_pause(actual_config_path, rule):
    """Whether a global Play/Pause key is set (1) or not (0)."""
    key = _vlc_setting(actual_config_path, "global-key-play-pause", "")
    return float(str(int(bool(key))) == str(rule["expected_global_key_play_pause"]))


def check_one_instance_when_started_from_file(actual_config_path, rule):
    value = _vlc_setting(actual_config_path, "one-instance-when-started-from-file", "1")
    return float(value == str(rule["expected_one_instance_when_started_from_file"]))
